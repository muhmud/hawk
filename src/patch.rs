//! Changes YAML by editing its text, so that what a program did not change stays as it
//! was written: comments, spacing, quoting, anchors and the digits of numbers.
//!
//! before   the documents of the text, as values
//! after    the documents that the text is to hold
//! patch    the edits to the syntax tree of the text that turn `before` into `after`
//!
//! A change that cannot be made in place replaces the smallest mapping or sequence
//! that holds it with newly written YAML, which drops the comments inside it. E.g. if
//! `ports: [80, 443]  # open` becomes `[443, 80]`, the line is written again and the
//! rest of the file is left alone.
//!
//! NOTE: `yaml::Editor` reads the result back and checks it with `holds()`, and writes
//! the file again from its values if the check fails. `patch()` relies on that check
//! for the cases it does not know, such as keys that are not strings.

use std::panic;
use std::str::FromStr;

use yaml_edit::{AsYaml, Document, Mapping, Sequence, YamlFile, YamlNode};

use crate::value::Value;

/// `text` edited so that its documents, which are `before`, become `after`. `None` if
/// the text cannot be edited: it does not parse, a changed document is not a mapping
/// or a sequence, or `after` has documents that `before` does not. Documents may be
/// missing from `after` if those left are unchanged.
pub fn edited(text: &str, before: &[Value<'static>], after: &[Value<'static>]) -> Option<String> {
    if before.len() < after.len() {
        return None;
    }
    // The position in `before` of each document of `after`, when some were removed.
    let mut kept = Vec::new();
    if before.len() > after.len() {
        let mut from = 0;
        for document in after {
            let place = from + before[from..].iter().position(|other| same(other, document))?;
            kept.push(place);
            from = place + 1;
        }
    }
    // `yaml_edit` panics on some trees it builds itself, and its message is of no use
    // to someone running hawk.
    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let result = panic::catch_unwind(|| {
        let parsed = YamlFile::parse(text);
        if !parsed.errors().is_empty() {
            return None;
        }
        let file = parsed.tree();
        let documents: Vec<Document> = file.documents().collect();
        if documents.len() != before.len() {
            return None;
        }
        if before.len() > after.len() {
            // The ranges of the documents cover the text, each from its `---` or the
            // comments above it.
            let range = |place: &usize| {
                let range = documents[*place].byte_range();
                text.get(range.start as usize..range.end as usize)
            };
            return kept.iter().map(range).collect();
        }
        for ((document, was), now) in documents.iter().zip(before).zip(after) {
            if same(was, now) {
                continue;
            }
            let root = match (document.as_mapping(), document.as_sequence()) {
                (Some(mapping), _) => YamlNode::Mapping(mapping),
                (_, Some(sequence)) => YamlNode::Sequence(sequence),
                _ => return None,
            };
            if !patch(&root, was, now) {
                return None;
            }
        }
        Some(file.to_string())
    });
    panic::set_hook(hook);
    result.ok().flatten()
}

/// Whether `a` and `b` are the same YAML value. Numbers are compared by value, so that
/// `1.10` read as a float and written back by a program as `1.1` is not a change.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same(a, b)),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|((a, x), (b, y))| a == b && same(x, y))
        }
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => false,
        _ if a == b => true,
        _ => match (written(a), written(b)) {
            (Some(a), Some(b)) if a == b => true,
            (Some(a), Some(b)) => matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(a), Ok(b)) if a == b),
            _ => false,
        },
    }
}

/// Whether `read`, the documents of an edited text, hold what the program asked for:
/// `after`, where `before` is what the text held. A value that the program left as it
/// was may differ if `aliased`, as a change to a value with an anchor shows through
/// each alias of it. E.g. with `a: &x {n: 1}` and `b: *x`, setting `a.n` to 2 also
/// makes `b.n` 2.
pub fn holds(before: &Value, after: &Value, read: &Value, aliased: bool) -> bool {
    if same(read, after) {
        return true;
    }
    if !aliased {
        return false;
    }
    match (before, after, read) {
        _ if same(before, after) => true,
        (Value::Object(before), Value::Object(after), Value::Object(read)) => {
            after.len() == read.len()
                && after.iter().zip(read.iter()).all(|((key, after), (name, read))| {
                    key == name && find(before, key).is_some_and(|(_, before)| holds(before, after, read, aliased))
                })
        }
        (Value::Array(before), Value::Array(after), Value::Array(read)) => {
            before.len() == after.len()
                && after.len() == read.len()
                && (0..after.len()).all(|place| holds(&before[place], &after[place], &read[place], aliased))
        }
        _ => false,
    }
}

/// `value` as YAML, without the line break that ends it.
fn written(value: &Value) -> Option<String> {
    let text = serde_saphyr::to_string(value).ok()?;
    Some(text.strip_suffix('\n').unwrap_or(&text).to_string())
}

/// Gives `take` a new node that holds `value`. `false` if no node could be made.
fn with(value: &Value, take: &mut dyn FnMut(&dyn AsYaml)) -> bool {
    let Some(document) = written(value).and_then(|text| Document::from_str(&text).ok()) else {
        return false;
    };
    if let Some(mapping) = document.as_mapping() {
        take(&mapping);
    } else if let Some(sequence) = document.as_sequence() {
        take(&sequence);
    } else if let Some(scalar) = document.as_scalar() {
        take(&scalar);
    } else {
        return false;
    }
    true
}

/// Edits `target`, which holds `before`, to hold `after`. `false` if it could not, in
/// which case `target` may be half edited and the caller replaces it whole.
fn patch(target: &YamlNode, before: &Value, after: &Value) -> bool {
    match (target, before, after) {
        (YamlNode::Mapping(mapping), Value::Object(old), Value::Object(new)) => fields(mapping, old, new),
        (YamlNode::Sequence(sequence), Value::Array(old), Value::Array(new)) => items(sequence, old, new),
        (YamlNode::Scalar(_), _, Value::Array(_) | Value::Object(_)) => false,
        (YamlNode::Scalar(scalar), _, new) => {
            let Some(text) = written(new).filter(|text| !text.contains('\n')) else {
                return false;
            };
            // A string that takes the place of a quoted string keeps the quotes it had.
            let quote = scalar.to_string().trim_start().chars().next();
            match (new, quote) {
                (Value::Str(new) | Value::Text(new), Some('"')) if scalar.is_quoted() => {
                    match serde_json::to_string(new) {
                        Ok(quoted) => scalar.set_value(&quoted),
                        Err(_) => return false,
                    }
                }
                (Value::Str(new) | Value::Text(new), Some('\'')) if scalar.is_quoted() && !new.contains('\n') => {
                    scalar.set_value(&format!("'{}'", new.replace('\'', "''")))
                }
                _ => scalar.set_value(&text),
            }
            true
        }
        _ => false,
    }
}

type Field = (String, Value<'static>);

fn find<'a>(fields: &'a [Field], key: &str) -> Option<&'a Field> {
    fields.iter().find(|(name, _)| name == key)
}

/// Edits `mapping` from the fields `old` to the fields `new`. A new key is put after
/// the key that precedes it in `new`.
fn fields(mapping: &Mapping, old: &[Field], new: &[Field]) -> bool {
    let kept = |from: &[Field], other: &[Field]| -> Vec<String> {
        from.iter()
            .filter(|(key, _)| find(other, key).is_some())
            .map(|(key, _)| key.clone())
            .collect()
    };
    // Keys in another order are not moved, so the mapping is written again.
    if kept(old, new) != kept(new, old) {
        return false;
    }
    for (key, _) in old.iter().filter(|(key, _)| find(new, key).is_none()) {
        // A key that a merge (`<<`) brings in is not in the text of this mapping.
        if mapping.remove(key.as_str()).is_none() {
            return false;
        }
    }
    let mut last: Option<&str> = None;
    for (key, value) in new {
        let key = key.as_str();
        let done = match find(old, key) {
            Some((_, was)) if same(was, value) => true,
            Some((_, was)) => {
                mapping.get(key).is_some_and(|child| patch(&child, was, value))
                    || with(value, &mut |node| mapping.set(key, node))
            }
            None => match last.filter(|last| mapping.contains_key(*last)) {
                Some(last) => with(value, &mut |node| {
                    mapping.insert_after(last, key, node);
                }),
                None => with(value, &mut |node| mapping.set(key, node)),
            },
        };
        if !done {
            return false;
        }
        last = Some(key);
    }
    true
}

/// The most pairs of items that `matched()` compares.
const MATCH_LIMIT: usize = 1 << 22;

/// Whether `new` is `old` after a change: the same value, or a mapping that keeps at
/// least half of the fields of `old` as they were.
fn alike(old: &Value, new: &Value) -> bool {
    match (old, new) {
        (Value::Object(was), Value::Object(now)) => {
            let kept = was
                .iter()
                .filter(|(key, value)| find(now, key).is_some_and(|(_, other)| same(value, other)));
            kept.count() * 2 >= was.len().max(1)
        }
        _ => same(old, new),
    }
}

/// The items of `gone` and `come` that are one item before and after, as pairs of
/// positions in order: the longest run of pairs that are `alike()`. E.g. for the rows
/// `a b c` of which a program removed `b` and changed a field of `c`, the pairs are
/// `(0, 0)` and `(2, 1)`. Empty if there are more than `MATCH_LIMIT` pairs to compare.
fn matched(gone: &[Value<'static>], come: &[Value<'static>]) -> Vec<(usize, usize)> {
    if gone.len().saturating_mul(come.len()) > MATCH_LIMIT {
        return Vec::new();
    }
    // `run[i][j]` is the most pairs among the items from `i` of `gone` and `j` of `come`.
    let mut run = vec![vec![0u32; come.len() + 1]; gone.len() + 1];
    for i in (0..gone.len()).rev() {
        for j in (0..come.len()).rev() {
            run[i][j] = match alike(&gone[i], &come[j]) {
                true => run[i + 1][j + 1] + 1,
                false => run[i + 1][j].max(run[i][j + 1]),
            };
        }
    }
    let (mut i, mut j, mut pairs) = (0, 0, Vec::new());
    while i < gone.len() && j < come.len() {
        if run[i][j] == run[i + 1][j] {
            i += 1;
        } else if run[i][j] == run[i][j + 1] {
            j += 1;
        } else {
            pairs.push((i, j));
            (i, j) = (i + 1, j + 1);
        }
    }
    pairs
}

/// Edits `sequence` from the items `old` to the items `new`. The items that differ are
/// those between the longest runs that the two share at their start and at their end.
/// Of those, an item that `matched()` pairs is edited where it stands, so that it
/// keeps its comments. Between two pairs, as many old items as new are edited in
/// order, and otherwise the old are removed and the new put in.
fn items(sequence: &Sequence, old: &[Value<'static>], new: &[Value<'static>]) -> bool {
    let front = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
    let back = old[front..]
        .iter()
        .rev()
        .zip(new[front..].iter().rev())
        .take_while(|(a, b)| same(a, b))
        .count();
    let (gone, come) = (&old[front..old.len() - back], &new[front..new.len() - back]);
    // The same items in another order: an item replaced where it stands would keep the
    // comment beside the item that stood there, so the sequence is written again.
    let mut left: Vec<&Value> = gone.iter().collect();
    let moved = gone.len() > 1
        && gone.len() == come.len()
        && come.iter().all(|item| {
            let place = left.iter().position(|other| same(other, item));
            place.map(|place| left.remove(place)).is_some()
        });
    if moved {
        return false;
    }
    let mut pairs = matched(gone, come);
    pairs.push((gone.len(), come.len()));
    // `place` is where the next item stands in the sequence as edited so far.
    let (mut i, mut j, mut place) = (0, 0, front);
    for (next_i, next_j) in pairs {
        let edit = |was: &Value, now: &Value, place: usize| {
            same(was, now)
                || sequence.get(place).is_some_and(|child| patch(&child, was, now))
                || with(now, &mut |node| {
                    sequence.set(place, node);
                })
        };
        if next_i - i == next_j - j {
            for (was, now) in gone[i..next_i].iter().zip(&come[j..next_j]) {
                if !edit(was, now, place) {
                    return false;
                }
                place += 1;
            }
        } else {
            for _ in i..next_i {
                if sequence.remove(place).is_none() {
                    return false;
                }
            }
            for item in &come[j..next_j] {
                if !with(item, &mut |node| sequence.insert(place, node)) {
                    return false;
                }
                place += 1;
            }
        }
        if next_i < gone.len() {
            if !edit(&gone[next_i], &come[next_j], place) {
                return false;
            }
            place += 1;
        }
        (i, j) = (next_i + 1, next_j + 1);
    }
    true
}
