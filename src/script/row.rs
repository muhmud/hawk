use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::os::raw::c_int;
use std::rc::Rc;
use std::str::FromStr;

use anyhow::{bail, Result};
use mlua::{AnyUserData, FromLua, Function, IntoLua, Lua, MetaMethod, Table, UserData, UserDataMethods};

use super::typed::{own, Typed};
use crate::decimal::Decimal;
use crate::native;
use crate::record::Row;
use crate::scalar::{Kind, Scalar};
use crate::stage::Acted;
use crate::value::Value;

/// A Lua function that is called once per row, with the row it reads from.
///
/// The row is passed to Lua as a single userdata, `handle()`, that is reused for every
/// call. It reads from whichever row is in `slot` at the time.
///
/// NOTE: the handle and the scope are made when first called for, as a lambda that hawk works
/// out itself is never called.
#[derive(Clone)]
pub struct RowFunction {
    lua: Lua,
    function: Function,
    handle: OnceCell<AnyUserData>,
    slot: Rc<RowSlot>,
    /// False for a function compiled by `expression()`, which reads the row through its
    /// environment and takes no argument.
    takes_row: bool,
    /// The state of the stream the function belongs to, which it is passed after the
    /// row.
    state: Option<Rc<State>>,
    /// Set for a function that may add rows, which is passed `emit` after the state.
    emitter: Option<Emitter>,
    /// The metatables of `copy_meta()`, for a row that is an object and one that is an
    /// array, made when first needed.
    copy_metas: Rc<RefCell<[Option<Table>; 2]>>,
    /// The names of the last row a `map` or `update` was given whose layout names its columns,
    /// which the rows after it share; see `Nulls::Every`.
    names: Rc<RefCell<Option<Rc<[String]>>>>,
    /// Whether the function is a lambda written without parameters, such as `|qty > 1|`,
    /// which is called with `scope` in place of the row; see `scope()`.
    scoped: bool,
    scope: OnceCell<Table>,
    /// The text of a function compiled by `expression()`.
    text: Option<String>,
    /// Set for a lambda whose body is assignments, such as `|qty = 2|`, which gives no
    /// value to test or compute.
    assigns: bool,
    /// The names that a function compiled by `expression()` reads when the row has no
    /// such field.
    globals: Option<Table>,
}

/// A function of two rows, as the condition of a join, e.g. `|o, c => o.at >= c.since|`,
/// which is called with a handle to each row.
pub struct PairFunction {
    function: Function,
    slots: [Rc<RowSlot>; 2],
    handles: [AnyUserData; 2],
}

impl PairFunction {
    pub fn new(lua: &Lua, function: Function) -> mlua::Result<Self> {
        let slots = [Rc::new(RowSlot::default()), Rc::new(RowSlot::default())];
        let handles = [
            lua.create_userdata(RowHandle(slots[0].clone()))?,
            lua.create_userdata(RowHandle(slots[1].clone()))?,
        ];
        Ok(PairFunction {
            function,
            slots,
            handles,
        })
    }

    /// The names of the function's parameters, e.g. `["o", "c"]`.
    pub fn parameters(&self, lua: &Lua) -> mlua::Result<Vec<String>> {
        let mut names = Vec::new();
        loop {
            let at = c_int::try_from(names.len() + 1).map_err(mlua::Error::external)?;
            // SAFETY: the closure reads the function on the stack and replaces it with a
            // string or nil, which can raise an error only for memory.
            let name: Option<String> = unsafe {
                lua.exec_raw(&self.function, |state| {
                    let name = mlua::ffi::lua_getlocal(state, std::ptr::null(), at);
                    match name.is_null() {
                        true => mlua::ffi::lua_pushnil(state),
                        false => drop(mlua::ffi::lua_pushstring(state, name)),
                    }
                    mlua::ffi::lua_remove(state, -2);
                })?
            };
            match name {
                Some(name) => names.push(name),
                None => return Ok(names),
            }
        }
    }

    /// The text of a lambda's expression, e.g. `o.id == c.id`, or `None` for any other
    /// function.
    pub fn body(&self, lua: &Lua) -> mlua::Result<Option<String>> {
        // SAFETY: as in `written()`, for the text alone.
        unsafe {
            lua.exec_raw(&self.function, |state| {
                lua_lambdabody(state, -1);
                mlua::ffi::lua_remove(state, -2);
            })
        }
    }

    /// Whether the function gives a true value for `left` and `right`, as Lua tests one.
    pub fn test(&self, left: Row<'_>, right: Row<'_>) -> mlua::Result<bool> {
        let given = self.slots[0].with(left, || {
            self.slots[1].with(right, || {
                self.function.call::<mlua::Value>((&self.handles[0], &self.handles[1]))
            })
        })?;
        Ok(!matches!(given, mlua::Value::Nil | mlua::Value::Boolean(false)))
    }
}

/// What `begin` returned for a stream. It is nil until the stream starts.
pub type State = RefCell<mlua::Value>;

/// The Lua function `emit`, with the rows it has been given since they were last taken.
#[derive(Clone)]
struct Emitter {
    function: Function,
    rows: Rc<RefCell<Vec<Value<'static>>>>,
}

impl Emitter {
    fn new(lua: &Lua) -> mlua::Result<Self> {
        let rows = Rc::new(RefCell::new(Vec::new()));
        let emitted = rows.clone();
        let function = lua.create_function(move |_, row: Table| {
            emitted.borrow_mut().push(from_table(row, 0)?);
            Ok(())
        })?;
        Ok(Emitter { function, rows })
    }
}

impl RowFunction {
    pub fn new(lua: &Lua, function: Function) -> mlua::Result<Self> {
        let slot = Rc::new(RowSlot::default());
        let scoped = scoped(lua, &function)?;
        let assigns = assigns(lua, &function)?;
        Ok(RowFunction {
            lua: lua.clone(),
            function,
            handle: OnceCell::new(),
            slot,
            takes_row: true,
            state: None,
            emitter: None,
            copy_metas: Default::default(),
            names: Default::default(),
            scoped,
            scope: OnceCell::new(),
            text: None,
            globals: None,
            assigns,
        })
    }

    fn handle(&self) -> mlua::Result<&AnyUserData> {
        if let Some(handle) = self.handle.get() {
            return Ok(handle);
        }
        let handle = self.lua.create_userdata(RowHandle(self.slot.clone()))?;
        Ok(self.handle.get_or_init(|| handle))
    }

    /// The table that a lambda without parameters is called with; see `scope()`.
    fn scope(&self) -> mlua::Result<&Table> {
        if let Some(scope) = self.scope.get() {
            return Ok(scope);
        }
        let scope = scope(&self.lua, &self.slot)?;
        Ok(self.scope.get_or_init(|| scope))
    }

    pub(super) fn function(&self) -> &Function {
        &self.function
    }

    /// The text of a function compiled by `expression()`.
    pub(super) fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// The same function, passed the state of a stream after the row.
    pub fn with_state(mut self, state: Option<Rc<State>>) -> Self {
        self.state = state;
        self
    }

    /// The same function, passed `emit` after the state.
    pub fn with_emit(mut self) -> mlua::Result<Self> {
        self.emitter = Some(Emitter::new(&self.lua)?);
        Ok(self)
    }

    /// The arguments that follow the row: the state, then `emit` if the function has
    /// one.
    fn extras(&self) -> (mlua::Value, Option<Function>) {
        let state = self
            .state
            .as_ref()
            .map_or(mlua::Value::Nil, |state| state.borrow().clone());
        (state, self.emitter.as_ref().map(|emitter| emitter.function.clone()))
    }

    /// Moves the rows given to `emit` since the last call into `rows`.
    fn take_emitted(&self, rows: &mut Vec<Value<'static>>) {
        if let Some(emitter) = &self.emitter {
            rows.append(&mut emitter.rows.borrow_mut());
        }
    }

    /// Compiles `text` as a Lua expression over a row. A name in it is a field of the
    /// row if the row has one that is not nil, and otherwise a name in `globals`. The
    /// row itself is `r`, e.g. `r[3] > 1`, and `at` is the one in `globals`. Neither
    /// name can be a field.
    pub fn expression(lua: &Lua, text: &str, globals: Table) -> mlua::Result<Self> {
        let mut function = RowFunction::new(lua, lua.create_function(|_, ()| Ok(()))?)?;
        let slot = function.slot.clone();
        let at = globals.get::<mlua::Value>("at")?;
        function.globals = Some(globals.clone());
        let index = lua.create_function(
            move |lua, (_, key): (Table, mlua::Value)| match slot.field(lua, &key)? {
                Passed::Value(mlua::Value::Nil) => globals.get::<mlua::Value>(key).map(Passed::Value),
                value => Ok(value),
            },
        )?;
        let meta = lua.create_table()?;
        meta.set("__index", index)?;
        let env = lua.create_table()?;
        env.raw_set("r", function.handle()?)?;
        env.raw_set("at", at)?;
        env.set_metatable(Some(meta))?;
        function.function = lua
            .load(format!("return {text}"))
            .set_name(format!("={text}"))
            .set_environment(env)
            .into_function()?;
        function.takes_row = false;
        function.text = Some(text.to_string());
        Ok(function)
    }

    pub fn call<R: mlua::FromLuaMulti>(&self, row: Row<'_>) -> mlua::Result<R> {
        self.slot.with(row, || {
            let result = match self.takes_row {
                true => {
                    let (state, emit) = self.extras();
                    match self.scoped {
                        true => self.function.call((self.scope()?, state, emit)),
                        false => self.function.call((self.handle()?, state, emit)),
                    }
                }
                false => self.function.call(()),
            };
            result.map_err(|error| self.hiding(&error).unwrap_or(error))
        })
    }

    /// What to say in place of `error` where it comes from calling a column that hides a
    /// function of the program, e.g. `date("2024-03-01")` for a row with a column `date`.
    /// It must be called while the slot holds the row.
    fn hiding(&self, error: &mlua::Error) -> Option<mlua::Error> {
        let globals = match self.scoped {
            true => self.lua.named_registry_value::<Table>(GLOBALS).ok()?,
            false => self.globals.clone()?,
        };
        let error = error.to_string();
        let error = error.split("\nstack traceback:").next()?;
        // Lua's message, e.g. `program:1: attempt to call a string value (global 'date')`.
        let (place, called) = error.rsplit_once("attempt to call a ")?;
        // `Error::runtime()` writes this before its message.
        let place = place.strip_prefix("runtime error: ").unwrap_or(place);
        let name = called.split_once(" value (global '")?.1.strip_suffix("')")?;
        let key = mlua::Value::String(self.lua.create_string(name).ok()?);
        let column = !matches!(self.slot.field(&self.lua, &key).ok()?, Passed::Value(mlua::Value::Nil));
        let callable = matches!(
            globals.get::<mlua::Value>(name).ok()?,
            mlua::Value::Function(_) | mlua::Value::UserData(_)
        );
        (column && callable).then(|| {
            mlua::Error::runtime(format!(
                "{place}{name} is a column here, which hides the function {name}(); name the row to call it, e.g. \
                 |r => {name}(r.{name})|"
            ))
        })
    }

    /// Calls the function and reads its result as Lua does in a condition: everything
    /// but `nil` and `false` is true.
    pub fn test(&self, row: Row<'_>) -> Result<bool> {
        self.valued()?;
        Ok(!matches!(
            self.call::<mlua::Value>(row)?,
            mlua::Value::Nil | mlua::Value::Boolean(false)
        ))
    }

    /// Calls the function as the action of a `match` rule. It returns a table to pass on
    /// in place of the row, the row itself to pass it on unchanged, or nil to drop it.
    /// Rows it gave to `emit` are added to `emitted`.
    pub fn act(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>) -> Result<Acted> {
        let result = self.call::<mlua::Value>(row)?;
        self.take_emitted(emitted);
        Ok(match result {
            mlua::Value::Nil => Acted::Drop,
            mlua::Value::UserData(data) if data.is::<RowHandle>() => Acted::Same,
            mlua::Value::Table(table) => Acted::Row(from_table(table, 0)?),
            other => bail!(
                "match: expected the action to return a table, the row or nil, got {}",
                other.type_name()
            ),
        })
    }

    /// Calls the function as an `insert`, with the row, which it cannot change. The row
    /// is passed on, and so are the table it returns and the rows it gives to `emit`.
    pub fn insert(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>) -> Result<Acted> {
        let result = self.call::<mlua::Value>(row)?;
        self.take_emitted(emitted);
        match result {
            mlua::Value::Nil => {}
            mlua::Value::Table(table) => emitted.push(from_table(table, 0)?),
            other => bail!(
                "insert: expected the function to return a table or nothing, got {}",
                other.type_name()
            ),
        }
        Ok(Acted::Same)
    }

    /// Calls the function as a `map` or an `update`, with a table that is a copy of the
    /// row. The table is passed on as the row once the function has changed it, unless
    /// the function returns another table to pass on, or false to drop the row, which
    /// only a `map`, with `dropping`, may. Fields keep the order they had in the row,
    /// at every depth; see `arrange()`.
    ///
    /// A null field of the row has no entry in the copy, and is passed on as null. A
    /// field that held a value and has no entry afterwards was set to `nil` by the
    /// function. It is removed from a row that names its own fields, such as one read
    /// from JSON. Where the layout names the columns, as for CSV, every row has every
    /// column, and the field is passed on as null.
    pub fn map(&self, row: Row<'_>, emitted: &mut Vec<Value<'static>>, dropping: bool) -> Result<Acted> {
        let name = if dropping { "map" } else { "update" };
        let fields = row.fields();
        let width = match &fields {
            Value::Array(items) => items.len(),
            _ => 0,
        };
        let nulls = match &fields {
            Value::Object(fields) if !row.layout.names_in_records() => Nulls::Every(self.names(fields)),
            Value::Object(fields) => Nulls::Some(
                fields
                    .iter()
                    .filter(|(_, value)| matches!(value.borrowed().infer(), Value::Null))
                    .map(|(name, _)| name.clone())
                    .collect(),
            ),
            _ => Nulls::Some(Vec::new()),
        };
        let mlua::Value::Table(copy) = row_to_lua(&self.lua, fields.borrowed())? else {
            bail!("{name}: the row is not an object or an array");
        };
        copy.set_metatable(Some(self.copy_meta(matches!(fields, Value::Array(_)))?))?;
        let (state, emit) = self.extras();
        UPDATING.set(Some((copy.to_pointer() as usize, nulls)));
        let result = self.slot.with(row, || {
            let result = self.function.call::<mlua::Value>((&copy, state, emit));
            result.map_err(|error| self.hiding(&error).unwrap_or(error))
        });
        let (_, nulls) = UPDATING.take().expect("set before the call");
        let result = result?;
        self.take_emitted(emitted);
        let table = match result {
            mlua::Value::Nil => copy.clone(),
            mlua::Value::Boolean(false) if dropping => return Ok(Acted::Drop),
            mlua::Value::Boolean(false) => bail!("update: the function returned false; map() drops rows"),
            mlua::Value::Table(table) => table,
            other if dropping => bail!(
                "map: expected the function to return a table, false or nothing, got {}",
                other.type_name()
            ),
            other => bail!(
                "update: expected the function to return a table or nothing, got {}",
                other.type_name()
            ),
        };
        let kept = table == copy;
        let mut updated = from_table(table, 0)?;
        if kept {
            updated = restored(updated, matches!(fields, Value::Object(_)), &nulls, width);
        }
        arrange(&mut updated, &fields);
        Ok(Acted::Row(updated))
    }

    /// The names of `fields`, shared with the last row that had the same names.
    fn names(&self, fields: &[(String, Value<'static>)]) -> Rc<[String]> {
        let mut known = self.names.borrow_mut();
        let same = known.as_ref().is_some_and(|names| {
            names.len() == fields.len() && names.iter().zip(fields).all(|(name, (field, _))| name == field)
        });
        if !same {
            *known = Some(fields.iter().map(|(name, _)| name.clone()).collect());
        }
        known.clone().expect("set above")
    }

    /// The metatable of the table a `map` or `update` is given, which makes `r[0]` the whole
    /// row as it arrived; see `Row::whole()`. For a row that is an array it also carries
    /// the mark of `array_meta()`. For a lambda without parameters, a name the row has no
    /// field for is read as the program sees it, as `scope()` reads it.
    fn copy_meta(&self, array: bool) -> mlua::Result<Table> {
        if let Some(meta) = &self.copy_metas.borrow()[array as usize] {
            return Ok(meta.clone());
        }
        let meta = self.lua.create_table()?;
        if array {
            meta.raw_set(ARRAY, true)?;
        }
        let slot = self.slot.clone();
        let globals: Option<Table> = match self.scoped {
            true => Some(self.lua.named_registry_value(GLOBALS)?),
            false => None,
        };
        let index = self
            .lua
            .create_function(move |lua, (_, key): (Table, mlua::Value)| match (key, &globals) {
                (mlua::Value::Integer(0), _) => slot.read(|row| to_lua(lua, row.whole()))?,
                (key @ mlua::Value::String(_), Some(globals)) => globals.get(key),
                _ => Ok(mlua::Value::Nil),
            })?;
        meta.raw_set("__index", index)?;
        self.copy_metas.borrow_mut()[array as usize] = Some(meta.clone());
        Ok(meta)
    }

    /// Calls the function as a `finish`, with the state and `emit`. The rows it gave to
    /// `emit` are added to `emitted`.
    pub fn end(&self, emitted: &mut Vec<Value<'static>>) -> Result<()> {
        self.function.call::<()>(self.extras())?;
        self.take_emitted(emitted);
        Ok(())
    }

    /// Calls the function as a `reduce`, with `value` and the row, and replaces `value`
    /// with what it returns.
    pub fn reduce(&self, row: Row<'_>, value: &State) -> Result<()> {
        let held = value.borrow().clone();
        let next = self.slot.with(row, || self.function.call((held, self.handle()?)))?;
        *value.borrow_mut() = next;
        Ok(())
    }

    /// What the function works out, where hawk can work it out itself. That needs a
    /// lambda whose text Lua kept and which reads nothing but the row, Lua's own functions
    /// and locals of the program that `constant()` takes. A local stands for the value it
    /// holds now, so this is called each time a stream runs.
    pub fn native(&self) -> Option<native::Expr> {
        if let Some(text) = &self.text {
            let shown = format!("'{text}'");
            let names = native::Names {
                reserved: &["r", "at"],
                makers: &makers(&self.lua, self.globals.as_ref(), text),
                ..Default::default()
            };
            let Some(expr) = native::parse_with(text, None, names) else {
                explain(&shown, &unread(text, None, names));
                return None;
            };
            return match self.replaced(&expr, self.globals.clone()) {
                Some(replaced) => {
                    explain(&shown, &replaced);
                    None
                }
                None => Some(expr),
            };
        }
        if self.emitter.is_some() {
            return None;
        }
        let (body, row) = written(&self.lua, &self.function).ok()?;
        let (body, row) = (body?, row?);
        let (parameter, shown) = match row.as_str() {
            "_ENV" => (None, format!("|{body}|")),
            row => (Some(row), format!("|{row} => {body}|")),
        };
        let mut env = mlua::Value::Nil;
        let mut locals = Vec::new();
        for upvalue in upvalues(&self.lua, &self.function).ok()? {
            if upvalue.name == "_ENV" {
                env = upvalue.value;
                continue;
            }
            let value = match upvalue.fixed {
                true => constant(&upvalue.value),
                false => Err("may change while the stream runs".to_string()),
            };
            match value {
                Ok(value) => locals.push(native::Local {
                    name: upvalue.name,
                    value,
                    written: false,
                }),
                Err(why) => {
                    explain(&shown, &format!("it reads `{}`, a local that {why}", upvalue.name));
                    return None;
                }
            }
        }
        for (name, value) in compiled(&self.lua, &self.function).ok()? {
            let value = constant(&value).ok()?;
            locals.push(native::Local {
                name,
                value,
                written: true,
            });
        }
        let env = match (parameter, env) {
            (None, _) => self.lua.named_registry_value::<Table>(GLOBALS).ok(),
            (Some(_), mlua::Value::Table(env)) => Some(env),
            (Some(_), _) => None,
        };
        let names = native::Names {
            locals: &locals,
            makers: &makers(&self.lua, env.as_ref(), &body),
            ..Default::default()
        };
        let Some(expr) = native::parse_with(&body, parameter, names) else {
            explain(&shown, &unread(&body, parameter, names));
            return None;
        };
        match self.replaced(&expr, env) {
            Some(replaced) => {
                explain(&shown, &replaced);
                None
            }
            None => Some(expr),
        }
    }

    /// Why a function of a library that `expr` calls is not, in `env`, the one Lua
    /// made, or `None` if each is. Lua's own are C functions, which no program makes.
    fn replaced(&self, expr: &native::Expr, env: Option<Table>) -> Option<String> {
        let called: Vec<_> = native::functions(expr)
            .into_iter()
            .filter_map(native::Function::library)
            .collect();
        if called.is_empty() {
            return None;
        }
        let Some(env) = env else {
            return Some("it cannot tell which functions it calls".to_string());
        };
        // `text:lower()` finds the function in the strings' metatable.
        let strings = self.lua.load("return getmetatable('').__index").eval::<Table>().ok();
        let own = |table: Option<Table>, name: &str| {
            table
                .and_then(|table| table.get::<Function>(name).ok())
                .is_some_and(|function| function.info().what == "C")
        };
        called
            .into_iter()
            .find(|(library, name)| {
                !own(env.get::<Table>(*library).ok(), name) || (*library == "string" && !own(strings.clone(), name))
            })
            .map(|(library, name)| format!("`{library}.{name}` is not Lua's own"))
    }

    pub fn compute(&self, row: Row<'_>) -> Result<Value<'static>> {
        self.valued()?;
        received(self.call(row)?)
    }

    /// Fails for a lambda whose body is assignments, which gives no value.
    fn valued(&self) -> Result<()> {
        match self.assigns {
            true => bail!("a lambda that assigns, such as `|qty = 2|`, gives no value; `==` compares"),
            false => Ok(()),
        }
    }
}

/// Holds the row that a `RowHandle` reads from, for the duration of one call into Lua.
#[derive(Default)]
struct RowSlot {
    current: Cell<Option<Row<'static>>>,
}

impl RowSlot {
    /// Makes `row` readable through the slot while `f` runs.
    fn with<R>(&self, row: Row<'_>, f: impl FnOnce() -> R) -> R {
        struct Clear<'a>(&'a RowSlot);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.current.set(None);
            }
        }
        // SAFETY: the extended lifetime never leaves this type. `read()` only lends the
        // row to a closure, and `Clear` empties the slot before `row` can expire.
        let row = unsafe { std::mem::transmute::<Row<'_>, Row<'static>>(row) };
        self.current.set(Some(row));
        let _clear = Clear(self);
        f()
    }

    fn read<R>(&self, f: impl FnOnce(Row<'_>) -> R) -> mlua::Result<R> {
        match self.current.get() {
            Some(row) => Ok(f(row)),
            None => Err(mlua::Error::runtime(
                "a row can only be used during the call that received it",
            )),
        }
    }

    /// The field for a Lua key: a string is a column name and an integer is a 1-based
    /// position, or one counted back from the end, where -1 is the last field. 0 is
    /// the whole row; see `Row::whole()`. Any other key gives nil.
    fn field(&self, lua: &Lua, key: &mlua::Value) -> mlua::Result<Passed> {
        self.read(|row| match key {
            mlua::Value::String(name) => pass(lua, row.named(&name.to_str()?)),
            mlua::Value::Integer(position) if *position >= 1 => pass(lua, row.at(*position as usize - 1)),
            mlua::Value::Integer(0) => pass(lua, row.whole()),
            mlua::Value::Integer(back) => match row.record.len().checked_sub(back.unsigned_abs() as usize) {
                Some(position) => pass(lua, row.at(position)),
                None => Ok(Passed::Value(mlua::Value::Nil)),
            },
            _ => Ok(Passed::Value(mlua::Value::Nil)),
        })?
    }
}

struct RowHandle(Rc<RowSlot>);

impl UserData for RowHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: mlua::Value| this.0.field(lua, &key));
        methods.add_meta_method(MetaMethod::Len, |_, this, ()| this.0.read(|row| row.record.len()));
        // `pairs(r)` goes over a copy of the row, in which a null field has no entry.
        methods.add_meta_method(MetaMethod::Pairs, |lua, this, ()| {
            let copy = this.0.read(|row| row_to_lua(lua, row.fields()))??;
            Ok((lua.globals().get::<Function>("next")?, copy))
        });
    }
}

/// Makes text from values with Lua's `string.format()`, for `format(template, ...)`.
#[derive(Clone)]
pub struct Template {
    lua: Lua,
    format: Function,
    template: mlua::LuaString,
}

impl Template {
    pub fn new(lua: &Lua, template: mlua::LuaString) -> mlua::Result<Self> {
        let format = lua.globals().get::<Table>("string")?.get("format")?;
        Ok(Template {
            lua: lua.clone(),
            format,
            template,
        })
    }

    /// The template filled in with `values`, where a null is the empty string.
    pub fn fill(&self, values: &[Value<'_>]) -> Result<String> {
        let mut arguments = vec![mlua::Value::String(self.template.clone())];
        for value in values {
            arguments.push(match value {
                Value::Null => mlua::Value::String(self.lua.create_string("")?),
                value => to_lua(&self.lua, value.borrowed())?,
            });
        }
        Ok(self.format.call::<String>(mlua::MultiValue::from_vec(arguments))?)
    }
}

/// The registry key of the table that holds the names a program sees; see `scope()`.
pub(super) const GLOBALS: &str = "hawk.globals";

/// Whether `function` is a lambda written without parameters, such as `|qty > 1|`.
/// hawk's Lua compiles one as a function whose only parameter is called `_ENV`.
pub(super) fn scoped(lua: &Lua, function: &Function) -> mlua::Result<bool> {
    // SAFETY: the closure reads the name of a parameter of the function on the stack
    // and replaces the function with a boolean, neither of which can raise an error.
    unsafe {
        lua.exec_raw::<bool>(function, |state| {
            let name = mlua::ffi::lua_getlocal(state, std::ptr::null(), 1);
            let scoped = !name.is_null() && std::ffi::CStr::from_ptr(name).to_bytes() == b"_ENV";
            mlua::ffi::lua_pop(state, 1);
            mlua::ffi::lua_pushboolean(state, scoped as i32);
        })
    }
}

/// Whether `function` is a lambda whose body is assignments, such as `|qty = 2|`.
fn assigns(lua: &Lua, function: &Function) -> mlua::Result<bool> {
    // SAFETY: the closure reads the function on the stack and replaces it with a
    // boolean, neither of which can raise an error.
    unsafe {
        lua.exec_raw::<bool>(function, |state| {
            let assigns = lua_lambdaassigns(state, -1) != 0;
            mlua::ffi::lua_pop(state, 1);
            mlua::ffi::lua_pushboolean(state, assigns as i32);
        })
    }
}

/// The constants that `function` reads of those such as `x` after `local x <const> = 5`,
/// whose names its text has but its upvalues do not.
fn compiled(lua: &Lua, function: &Function) -> mlua::Result<Vec<(String, mlua::Value)>> {
    // SAFETY: the closure reads the function on the stack and replaces it with a string
    // and a value for each constant. It makes room for them first, and an error is caught
    // by `exec_raw()`.
    let found = unsafe {
        lua.exec_raw::<mlua::MultiValue>(function, |state| {
            let at = mlua::ffi::lua_gettop(state);
            for n in 1.. {
                mlua::ffi::luaL_checkstack(state, 3, std::ptr::null());
                if lua_foldedconstant(state, at, n) == 0 {
                    break;
                }
            }
            mlua::ffi::lua_remove(state, at);
        })?
    };
    let mut found = found.into_iter();
    let mut constants = Vec::new();
    while let (Some(name), Some(value)) = (found.next(), found.next()) {
        constants.push((String::from_lua(name, lua)?, value));
    }
    Ok(constants)
}

/// The text of a lambda's expression and the name of its first parameter, or `None` for
/// each that `function` does not have.
fn written(lua: &Lua, function: &Function) -> mlua::Result<(Option<String>, Option<String>)> {
    // SAFETY: the closure reads the function on the stack and replaces it with two
    // strings or nils, which can raise an error only for memory.
    unsafe {
        lua.exec_raw(function, |state| {
            lua_lambdabody(state, -1);
            mlua::ffi::lua_pushvalue(state, -2);
            let name = mlua::ffi::lua_getlocal(state, std::ptr::null(), 1);
            match name.is_null() {
                true => mlua::ffi::lua_pushnil(state),
                false => drop(mlua::ffi::lua_pushstring(state, name)),
            }
            // The two copies of the function, below the name and below the text.
            mlua::ffi::lua_remove(state, -2);
            mlua::ffi::lua_remove(state, -3);
        })
    }
}

/// The makers that `body` may name which are hawk's own in `env`.
fn makers(lua: &Lua, env: Option<&Table>, body: &str) -> Vec<native::Maker> {
    let Some(env) = env else {
        return Vec::new();
    };
    native::Maker::all()
        .filter(|maker| body.contains(maker.name()) && own(lua, env, *maker))
        .collect()
}

/// A name that a function reads from around it: a local of the program, or `_ENV`.
pub(super) struct Upvalue {
    pub(super) name: String,
    pub(super) value: mlua::Value,
    /// Whether it keeps its value while a stream runs; see `vendor/README.md`.
    fixed: bool,
}

pub(super) fn upvalues(lua: &Lua, function: &Function) -> mlua::Result<Vec<Upvalue>> {
    // SAFETY: the closure reads the function on the stack and replaces it with a value, a
    // boolean and a string for each upvalue. It makes room for them first, and an error
    // is caught by `exec_raw()`.
    let found = unsafe {
        lua.exec_raw::<mlua::MultiValue>(function, |state| {
            let at = mlua::ffi::lua_gettop(state);
            for n in 1.. {
                mlua::ffi::luaL_checkstack(state, 4, std::ptr::null());
                let name = mlua::ffi::lua_getupvalue(state, at, n);
                if name.is_null() {
                    break;
                }
                let fixed = lua_upvaluefixed(state, at, n);
                mlua::ffi::lua_pushboolean(state, fixed);
                mlua::ffi::lua_pushstring(state, name);
            }
            mlua::ffi::lua_remove(state, at);
        })?
    };
    let mut found = found.into_iter();
    let mut upvalues = Vec::new();
    while let (Some(value), Some(fixed), Some(name)) = (found.next(), found.next(), found.next()) {
        upvalues.push(Upvalue {
            name: String::from_lua(name, lua)?,
            value,
            fixed: bool::from_lua(fixed, lua)?,
        });
    }
    Ok(upvalues)
}

/// A function as text, with what it needs to run in another hawk.
pub(super) struct Portable {
    /// E.g. `function(lo) return orders:get(lo) end`.
    pub text: String,
    /// The locals it reads from around it, by name.
    pub captured: Vec<(String, mlua::Value)>,
}

/// `function` as it can be sent to another hawk, or why it cannot.
pub(super) fn portable(lua: &Lua, function: &Function) -> mlua::Result<Portable> {
    // SAFETY: the closure replaces the function on the stack with a string or nil, which
    // can raise an error only for memory.
    let text: Option<String> = unsafe {
        lua.exec_raw(function, |state| {
            lua_functiontext(state, -1);
            mlua::ffi::lua_remove(state, -2);
        })?
    };
    let Some(text) = text else {
        return Err(mlua::Error::runtime(
            "expected text, or a function written as function(...) ... end",
        ));
    };
    Ok(Portable {
        text: format!("function{text}"),
        captured: captured(lua, function)?,
    })
}

/// `function`, which may be a lambda, as it can be sent to another hawk.
pub(super) fn portable_lambda(lua: &Lua, function: &Function) -> mlua::Result<Portable> {
    if assigns(lua, function)? {
        return Err(mlua::Error::runtime(
            "a lambda that assigns cannot be sent; give the columns in a table, e.g. update { qty = |qty * 2| }",
        ));
    }
    let (Some(body), _) = written(lua, function)? else {
        return portable(lua, function);
    };
    let parameters = parameters(lua, function)?;
    Ok(Portable {
        text: match parameters.first().map(String::as_str) {
            Some("_ENV") => format!("|{body}|"),
            _ => format!("|{} => {body}|", parameters.join(", ")),
        },
        captured: captured(lua, function)?,
    })
}

/// The names of the parameters of `function`.
fn parameters(lua: &Lua, function: &Function) -> mlua::Result<Vec<String>> {
    // SAFETY: the closure reads the function on the stack and replaces it with a string
    // for each parameter. It makes room for them first, and an error is caught by
    // `exec_raw()`.
    let names = unsafe {
        lua.exec_raw::<mlua::MultiValue>(function, |state| {
            let at = mlua::ffi::lua_gettop(state);
            for n in 1.. {
                mlua::ffi::luaL_checkstack(state, 3, std::ptr::null());
                mlua::ffi::lua_pushvalue(state, at);
                // This reads the function at the top of the stack.
                let name = mlua::ffi::lua_getlocal(state, std::ptr::null(), n);
                mlua::ffi::lua_pop(state, 1);
                if name.is_null() {
                    break;
                }
                mlua::ffi::lua_pushstring(state, name);
            }
            mlua::ffi::lua_remove(state, at);
        })?
    };
    names.into_iter().map(|name| String::from_lua(name, lua)).collect()
}

/// The locals that `function` reads from around it, or why they cannot be sent.
fn captured(lua: &Lua, function: &Function) -> mlua::Result<Vec<(String, mlua::Value)>> {
    let mut captured = compiled(lua, function)?;
    for upvalue in upvalues(lua, function)? {
        if upvalue.name == "_ENV" {
            continue;
        }
        if !upvalue.fixed {
            return Err(mlua::Error::runtime(format!(
                "a function assigns the local `{0}`, which the server could not change here; return the value, or \
                 give `{0}` as an argument",
                upvalue.name
            )));
        }
        captured.push((upvalue.name, upvalue.value));
    }
    Ok(captured)
}

/// The constant that a local which holds `value` stands for, or what keeps its lambda in
/// Lua.
fn constant(value: &mlua::Value) -> Result<native::Expr, String> {
    Ok(match value {
        mlua::Value::Nil => native::Expr::Nil,
        mlua::Value::Boolean(value) => native::Expr::Bool(*value),
        mlua::Value::Integer(value) => native::Expr::Int(*value),
        mlua::Value::Number(value) if value.is_finite() => native::Expr::Float(*value),
        mlua::Value::String(text) => match text.to_str() {
            Ok(text) => native::Expr::Text(text.to_string()),
            Err(_) => return Err("holds text that is not UTF-8".to_string()),
        },
        mlua::Value::Table(_) => return Err("holds a table; copy the field it needs to a local".to_string()),
        other => match from_lua(other.clone(), 0) {
            Ok(Value::Scalar(scalar)) => match scalar.kind() {
                kind @ (Kind::Money | Kind::Enum) => return Err(format!("holds a value of the kind {}", kind.name())),
                _ => native::Expr::Scalar(scalar),
            },
            _ => return Err(format!("holds a {}", other.type_name())),
        },
    })
}

/// `function` in a form to call where there is no row, as `begin` and `finish` do. A
/// lambda written without parameters, such as `|print("done")|`, is called with the
/// names a program sees and no other argument.
pub(super) fn rowless(lua: &Lua, function: Function) -> mlua::Result<Function> {
    if !scoped(lua, &function)? {
        return Ok(function);
    }
    let globals: Table = lua.named_registry_value(GLOBALS)?;
    lua.create_function(move |_, _: mlua::MultiValue| function.call::<mlua::Value>(&globals))
}

/// The table a lambda without parameters is called with. A name read from it is the
/// field of the row in `slot` if the row has one that is not nil, and otherwise the
/// name as the program sees it, such as a function of hawk's.
fn scope(lua: &Lua, slot: &Rc<RowSlot>) -> mlua::Result<Table> {
    let globals: Table = lua.named_registry_value(GLOBALS)?;
    let slot = slot.clone();
    let index = lua.create_function(
        move |lua, (_, key): (Table, mlua::Value)| match slot.field(lua, &key)? {
            Passed::Value(mlua::Value::Nil) => globals.get::<mlua::Value>(key).map(Passed::Value),
            value => Ok(value),
        },
    )?;
    let meta = lua.create_table()?;
    meta.set("__index", index)?;
    let scope = lua.create_table()?;
    scope.set_metatable(Some(meta))?;
    Ok(scope)
}

/// Why `body` is not native, from where `native::parse_with()` stops reading it.
fn unread(body: &str, row: Option<&str>, names: native::Names<'_>) -> String {
    match native::unread(body, row, names) {
        Some(part) => format!("hawk does not work out `{part}`"),
        None => "hawk does not work it out".to_string(),
    }
}

/// Names `shown`, a lambda or expression that Lua runs, and why, on standard error,
/// once, when `--explain` asks.
fn explain(shown: &str, why: &str) {
    thread_local! {
        static EXPLAINED: RefCell<std::collections::HashSet<String>> = RefCell::default();
    }
    if !native::EXPLAIN.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if EXPLAINED.with_borrow_mut(|explained| explained.insert(shown.to_string())) {
        eprintln!("hawk: explain: {shown} runs in Lua, as {why}");
    }
}

thread_local! {
    /// The table that the `map` or `update` now running was given, as a pointer, and the fields
    /// of its row that may be null and so have no entry in it. `has()` reads this.
    static UPDATING: RefCell<Option<(usize, Nulls)>> = const { RefCell::new(None) };
}

/// The fields of a row given to a `map` or `update` that may be null, and so have no entry in
/// the table it is given.
enum Nulls {
    /// Every field of the row, as for a CSV row. The layout names the columns, so every
    /// row has every one of them, null or not.
    Every(Rc<[String]>),
    /// These fields, which are null in a row that names its own fields.
    Some(Vec<String>),
}

impl Nulls {
    fn names(&self) -> &[String] {
        match self {
            Nulls::Every(names) => names,
            Nulls::Some(names) => names,
        }
    }
}

/// `has(row, key)`: whether a row or a table has the field `key`, even if it holds a
/// null. For the table a `map` or `update` was given, a field that is null in the row counts.
pub(super) fn has(row: mlua::Value, key: mlua::Value) -> mlua::Result<bool> {
    match row {
        mlua::Value::UserData(data) => {
            let handle = data.borrow::<RowHandle>()?;
            handle.0.read(|row| match &key {
                mlua::Value::String(name) => name.to_str().is_ok_and(|name| row.has(&name)),
                mlua::Value::Integer(position) => *position >= 1 && *position as usize <= row.record.len(),
                _ => false,
            })
        }
        mlua::Value::Table(table) => {
            if !table.raw_get::<mlua::Value>(&key)?.is_nil() {
                return Ok(true);
            }
            let mlua::Value::String(name) = key else {
                return Ok(false);
            };
            let name = name.to_str()?;
            Ok(UPDATING.with_borrow(|updating| {
                updating.as_ref().is_some_and(|(copy, nulls)| {
                    *copy == table.to_pointer() as usize && nulls.names().iter().any(|null| **null == *name)
                })
            }))
        }
        _ => Ok(false),
    }
}

/// The key that marks the metatable of a table made from an array; see `array_meta()`.
const ARRAY: &str = "hawk.array";

/// The metatable shared by every Lua table that stands for an array. `from_table()`
/// reads such a table back as an array whatever it holds, so `[]` and `[1,null,3]`
/// come back as they were.
pub(super) fn array_meta(lua: &Lua) -> mlua::Result<Table> {
    if let Some(meta) = lua.named_registry_value::<Option<Table>>(ARRAY)? {
        return Ok(meta);
    }
    let meta = lua.create_table()?;
    meta.raw_set(ARRAY, true)?;
    lua.set_named_registry_value(ARRAY, &meta)?;
    Ok(meta)
}

/// The Lua value for a field of a row. A null field is `nil`.
///
/// NOTE: a null inside an array or object is the `null` global, which is
/// `mlua::Value::NULL`, so that the table has an entry for it. `from_lua()` reads both
/// as null.
pub(super) fn to_lua(lua: &Lua, value: Value<'_>) -> mlua::Result<mlua::Value> {
    convert(lua, value, |lua, value| match value {
        Value::Null => Ok(mlua::Value::NULL),
        value => to_lua(lua, value),
    })
}

/// The Lua table for a whole row, as `map` and `update` give it. A null field has no entry.
fn row_to_lua(lua: &Lua, row: Value<'_>) -> mlua::Result<mlua::Value> {
    convert(lua, row, to_lua)
}

/// The Lua value for `value`, with `inner` giving the value of each item of an array
/// and field of an object.
fn convert(
    lua: &Lua,
    value: Value<'_>,
    inner: fn(&Lua, Value<'_>) -> mlua::Result<mlua::Value>,
) -> mlua::Result<mlua::Value> {
    Ok(match value.infer() {
        Value::Null => mlua::Value::Nil,
        Value::Bool(value) => mlua::Value::Boolean(value),
        Value::Int(value) => mlua::Value::Integer(value),
        Value::Float(value) => mlua::Value::Number(value),
        Value::Str(value) | Value::Text(value) => mlua::Value::String(lua.create_string(&*value)?),
        Value::Array(items) => {
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (index, item) in items.iter().enumerate() {
                table.raw_set(index + 1, inner(lua, item.borrowed())?)?;
            }
            table.set_metatable(Some(array_meta(lua)?))?;
            mlua::Value::Table(table)
        }
        Value::Object(fields) => {
            let table = lua.create_table_with_capacity(0, fields.len())?;
            for (name, value) in fields.iter() {
                table.raw_set(name.as_str(), inner(lua, value.borrowed())?)?;
            }
            mlua::Value::Table(table)
        }
        Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => {
            let (mantissa, scale) = small.parts();
            Passed::Decimal(mantissa, scale).into_lua(lua)?
        }
        Value::Scalar(scalar) => mlua::Value::UserData(lua.create_userdata(Typed(scalar))?),
    })
}

unsafe extern "C-unwind" {
    // Pushes the text of a lambda's expression, or nil; see `vendor/README.md`.
    fn lua_lambdabody(state: *mut mlua::ffi::lua_State, idx: c_int);
    // Pushes the text of a function from its parameters on, or nil.
    fn lua_functiontext(state: *mut mlua::ffi::lua_State, idx: c_int);
    // Whether a lambda's body is assignments; see `vendor/README.md`.
    fn lua_lambdaassigns(state: *mut mlua::ffi::lua_State, idx: c_int) -> c_int;
    // Whether a function reads a compile-time constant; see `vendor/README.md`.
    fn lua_foldedconstant(state: *mut mlua::ffi::lua_State, idx: c_int, n: c_int) -> c_int;
    // Whether a function's upvalue keeps its value; see `vendor/README.md`.
    fn lua_upvaluefixed(state: *mut mlua::ffi::lua_State, idx: c_int, n: c_int) -> c_int;
    // The decimals of hawk's Lua; see `vendor/README.md`.
    fn lua_isdecimal(state: *mut mlua::ffi::lua_State, idx: c_int) -> c_int;
    fn lua_todecimal(state: *mut mlua::ffi::lua_State, idx: c_int, scale: *mut c_int) -> i64;
    fn lua_pushdecimal(state: *mut mlua::ffi::lua_State, mantissa: i64, scale: c_int);
}

/// A value on its way to or from Lua, which mlua takes as an argument or a result of a
/// function. A small decimal goes straight to and from the Lua stack as the mantissa
/// and scale of a number of hawk's Lua. `pass()` makes one and `received()` reads one.
///
/// NOTE: mlua has no value for such a decimal. Where one arrives as a `mlua::Value` it
/// is an `Other`, which keeps it exact but costs a reference, and `from_lua()` reads it
/// from its text.
pub(super) enum Passed {
    Value(mlua::Value),
    Decimal(i64, u8),
}

impl IntoLua for Passed {
    fn into_lua(self, lua: &Lua) -> mlua::Result<mlua::Value> {
        match self {
            Passed::Value(value) => Ok(value),
            // SAFETY: pushing a number cannot raise an error.
            Passed::Decimal(mantissa, scale) => unsafe {
                lua.exec_raw((), |state| lua_pushdecimal(state, mantissa, c_int::from(scale)))
            },
        }
    }

    unsafe fn push_into_stack(self, lua: &mlua::RawLua) -> mlua::Result<()> {
        match self {
            Passed::Value(value) => value.push_into_stack(lua),
            Passed::Decimal(mantissa, scale) => {
                lua_pushdecimal(lua.state(), mantissa, c_int::from(scale));
                Ok(())
            }
        }
    }
}

impl FromLua for Passed {
    fn from_lua(value: mlua::Value, _: &Lua) -> mlua::Result<Self> {
        Ok(Passed::Value(value))
    }

    unsafe fn from_stack(idx: c_int, lua: &mlua::RawLua) -> mlua::Result<Self> {
        if lua_isdecimal(lua.state(), idx) == 0 {
            return Ok(Passed::Value(mlua::Value::from_stack(idx, lua)?));
        }
        let mut scale = 0;
        let mantissa = lua_todecimal(lua.state(), idx, &mut scale);
        Ok(Passed::Decimal(mantissa, scale as u8))
    }
}

/// `value` to give to Lua, as `to_lua()` does.
pub(super) fn pass(lua: &Lua, value: Value<'_>) -> mlua::Result<Passed> {
    Ok(match value.infer() {
        Value::Scalar(Scalar::Decimal(Decimal::Small(small))) => Passed::Decimal(small.mantissa(), small.scale()),
        value => Passed::Value(to_lua(lua, value)?),
    })
}

/// What Lua gave, as `from_lua()` reads it.
pub(super) fn received(passed: Passed) -> Result<Value<'static>> {
    match passed {
        Passed::Decimal(mantissa, scale) => Ok(Value::Scalar(Scalar::Decimal(Decimal::fit(
            mantissa.into(),
            scale.into(),
        )))),
        Passed::Value(value) => from_lua(value, 0),
    }
}

/// Puts the fields of every object in `updated` in the order they have in `original`,
/// the value it was made from. Fields that `original` lacks follow in the order they
/// were added.
fn arrange(updated: &mut Value<'static>, original: &Value<'_>) {
    match (updated, original) {
        (Value::Object(fields), Value::Object(known)) => {
            // A field is looked for first just after the one before it, where it is
            // when the order has not changed.
            let mut next = 0;
            let mut place = |name: &str| {
                let found = match known.get(next) {
                    Some((known, _)) if known == name => Some(next),
                    _ => known.iter().position(|(known, _)| known == name),
                };
                next = found.map_or(next, |found| found + 1);
                found.unwrap_or(known.len())
            };
            let fields = fields.to_mut();
            let mut placed: Vec<(usize, (String, Value<'static>))> =
                fields.drain(..).map(|field| (place(&field.0), field)).collect();
            if !placed.is_sorted_by_key(|(place, _)| *place) {
                placed.sort_by_key(|(place, _)| *place);
            }
            for (place, (name, mut value)) in placed {
                if let Some((_, known)) = known.get(place) {
                    arrange(&mut value, known);
                }
                fields.push((name, value));
            }
        }
        (Value::Array(items), Value::Array(known)) => {
            for (item, known) in items.to_mut().iter_mut().zip(known.iter()) {
                arrange(item, known);
            }
        }
        _ => {}
    }
}

/// Gives `updated`, the copy of a row that a `map` or `update` changed, the fields that it
/// has no entry for because they were null in the row. `named` says whether the row
/// was an object, and `width` is the length of one that was an array.
fn restored(updated: Value<'static>, named: bool, nulls: &Nulls, width: usize) -> Value<'static> {
    match updated {
        Value::Object(fields) if named => {
            let mut fields = fields.into_owned();
            // A name is looked for first just after the field found before it, where it
            // is when the fields keep the order of the row.
            let mut next = 0;
            let mut missing = Vec::new();
            for name in nulls.names() {
                let found = match fields.get(next) {
                    Some((field, _)) if field == name => Some(next),
                    _ => fields.iter().position(|(field, _)| field == name),
                };
                match found {
                    Some(found) => next = found + 1,
                    None => missing.push((name.clone(), Value::Null)),
                }
            }
            fields.extend(missing);
            Value::Object(Cow::Owned(fields))
        }
        Value::Array(items) if items.len() < width => {
            let mut items = items.into_owned();
            items.resize(width, Value::Null);
            Value::Array(Cow::Owned(items))
        }
        Value::Object(fields) if width > 0 => {
            let places: Option<Vec<usize>> = fields
                .iter()
                .map(|(name, _)| name.parse().ok().filter(|place| *place >= 1))
                .collect();
            let size = places
                .as_ref()
                .map_or(0, |places| places.iter().copied().max().unwrap_or(0).max(width));
            let Some(places) = places.filter(|places| size - places.len() <= MAX_GAPS) else {
                return Value::Object(fields);
            };
            let mut items = vec![Value::Null; size];
            for (place, (_, value)) in places.into_iter().zip(fields.into_owned()) {
                items[place - 1] = value;
            }
            Value::Array(Cow::Owned(items))
        }
        other => other,
    }
}

/// The row that a `reduce` gives for its last value: the value itself if it is a table,
/// and otherwise a row with the value as its only field.
pub fn reduced(value: mlua::Value) -> Result<Value<'static>> {
    Ok(match from_lua(value, 0)? {
        row @ (Value::Array(_) | Value::Object(_)) => row,
        value => Value::Array(Cow::Owned(vec![value])),
    })
}

/// The deepest nesting of tables that `from_lua()` follows, which stops a table that
/// contains itself.
const MAX_DEPTH: usize = 64;

pub(super) fn from_lua(value: mlua::Value, depth: usize) -> Result<Value<'static>> {
    Ok(match value {
        mlua::Value::Nil => Value::Null,
        mlua::Value::LightUserData(null) if null.0.is_null() => Value::Null,
        mlua::Value::Boolean(value) => Value::Bool(value),
        mlua::Value::Integer(value) => Value::Int(value),
        mlua::Value::Number(value) => Value::Float(value),
        mlua::Value::String(value) => Value::Str(Cow::Owned(value.to_str()?.to_string())),
        mlua::Value::Table(_) if depth == MAX_DEPTH => bail!("a column holds tables nested more than {MAX_DEPTH} deep"),
        mlua::Value::Table(table) => from_table(table, depth)?,
        mlua::Value::UserData(data) => match (data.borrow::<Typed>(), data.borrow::<RowHandle>()) {
            (Ok(typed), _) => Value::Scalar(typed.0.clone()),
            (_, Ok(handle)) => present(handle.0.read(|row| row.fields())?),
            _ => bail!("a column cannot hold a value of type userdata"),
        },
        // A decimal that Lua holds as a number, which mlua gives as `Other`.
        mlua::Value::Other(_) => Value::Scalar(Scalar::Decimal(Decimal::from_str(&value.to_string()?)?)),
        other => bail!("a column cannot hold a value of type {}", other.type_name()),
    })
}

/// `row` without its null fields, as `pairs()` of a row gives them.
pub(super) fn present(row: Value<'static>) -> Value<'static> {
    match row {
        Value::Object(fields) => Value::Object(Cow::Owned(
            fields
                .into_owned()
                .into_iter()
                .filter(|(_, value)| !matches!(value, Value::Null))
                .collect(),
        )),
        row => row,
    }
}

/// The most places with no entry that an array read by `from_table()` may have, each
/// of which becomes a null, e.g. `a[1e9] = 1` on an empty array is refused.
const MAX_GAPS: usize = 1 << 20;

/// A table made from an array, or by `array()`, is an array as long as its keys are
/// positive integers, and a place with no entry is null. So is any other table whose
/// keys are exactly `1..n`. Any other table, including an empty one, is an object with
/// its keys in the order they were added; see `vendor/README.md`.
fn from_table(table: Table, depth: usize) -> Result<Value<'static>> {
    let marked = table
        .metatable()
        .is_some_and(|meta| meta.raw_get::<Option<bool>>(ARRAY).ok().flatten() == Some(true));
    let length = table.raw_len();
    let mut fields = Vec::new();
    let mut places = Some(Vec::new());
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        let name = match &key {
            mlua::Value::String(name) => name.to_str()?.to_string(),
            mlua::Value::Integer(index) => index.to_string(),
            other => bail!("a table in a column cannot have a key of type {}", other.type_name()),
        };
        match (key_place(&key), &mut places) {
            (Some(place), Some(places)) => places.push(place),
            _ => places = None,
        }
        fields.push((name, from_lua(value, depth + 1)?));
    }
    match places {
        Some(places) if marked || (length > 0 && places.len() == length) => {
            let size = places.iter().copied().max().unwrap_or(0);
            if size - places.len() > MAX_GAPS {
                bail!(
                    "an array has an item at {size} but only {} items; fill it in order",
                    places.len()
                );
            }
            let mut items = vec![Value::Null; size];
            for (place, (_, value)) in places.into_iter().zip(fields) {
                items[place - 1] = value;
            }
            Ok(Value::Array(Cow::Owned(items)))
        }
        _ => Ok(Value::Object(Cow::Owned(fields))),
    }
}

/// The rows that `rows`, a list of tables of named columns or one such table, holds for
/// `from()`, and the
/// names of the columns in the order they first appear. A row without a column has a
/// null in it, e.g. `{ { a = 1 }, { b = 2 } }` gives the columns `a, b` and the rows
/// `1, null` and `null, 2`.
pub fn from_rows(rows: Table) -> Result<(Vec<String>, Vec<Vec<Value<'static>>>)> {
    let mut names: Vec<String> = Vec::new();
    let mut found = Vec::new();
    // A table of named fields and no list, e.g. `{ a = 1 }`, is one row.
    let single = rows.raw_len() == 0 && rows.pairs::<mlua::Value, mlua::Value>().next().is_some();
    let items: Vec<mlua::Result<mlua::Value>> = match single {
        true => vec![Ok(mlua::Value::Table(rows))],
        false => rows.sequence_values::<mlua::Value>().collect(),
    };
    for (place, row) in items.into_iter().enumerate() {
        let fields = match row? {
            mlua::Value::Table(row) => match from_table(row, 0)? {
                Value::Object(fields) => fields.into_owned(),
                _ => bail!(
                    "from: row {} is a list; give each row its column names, e.g. {{ id = 1 }}",
                    place + 1
                ),
            },
            other => bail!(
                "from: row {} is {}, not a table of columns",
                place + 1,
                other.type_name()
            ),
        };
        for (name, _) in &fields {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        found.push(fields);
    }
    let rows = found
        .into_iter()
        .map(|mut fields| {
            names
                .iter()
                .map(|name| match fields.iter().position(|(field, _)| field == name) {
                    Some(place) => std::mem::replace(&mut fields[place].1, Value::Null),
                    None => Value::Null,
                })
                .collect()
        })
        .collect();
    Ok((names, rows))
}

/// The 1-based place in an array that a table key stands for, if it is one.
fn key_place(key: &mlua::Value) -> Option<usize> {
    match key {
        mlua::Value::Integer(index) if *index >= 1 => usize::try_from(*index).ok(),
        _ => None,
    }
}
