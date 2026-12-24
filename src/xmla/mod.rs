//! XMLA, the SOAP protocol by which Excel, Tableau and other OLAP clients read cubes:
//! `Discover` asks for a rowset of what the server holds, and `Execute` runs an MDX
//! statement. `answer()` takes a request's body and gives the reply's.
//!
//! Glossary:
//!   session   an id a client asks for with `BeginSession` and sends back with each
//!             request. hawk keeps no state for one, so any id is accepted
//!   fault     a SOAP reply that carries an error, with the status 500

pub mod eval;
pub mod mdx;
pub mod model;
pub mod rowsets;
mod xml;

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, bail, Result};

use self::model::{Cube, Facts};
use self::rowsets::Rowset;
use self::xml::{escape, Element};

const ENVELOPE: &str =
    r#"<?xml version="1.0" encoding="UTF-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">"#;
const XMLA: &str = "urn:schemas-microsoft-com:xml-analysis";

/// What a server says of its cubes.
pub struct Served<'a> {
    pub catalog: &'a str,
    pub cubes: &'a [Cube],
    pub facts: &'a dyn Facts,
}

/// The status and body of the reply to the request `body`.
pub fn answer(body: &str, served: &Served<'_>) -> (u16, String) {
    let request = match xml::parse(body) {
        Ok(request) => request,
        Err(error) => return (500, fault(None, &format!("the request is not XML: {error}"))),
    };
    let session = session(&request);
    match reply(&request, served) {
        Ok(text) => (200, envelope(session.as_deref(), &text)),
        Err(error) => (500, fault(session.as_deref(), &format!("{error:#}"))),
    }
}

/// The session id to send back: a new one for `BeginSession`, the one sent otherwise.
fn session(request: &Element) -> Option<String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let header = request.child("Header")?;
    if header.child("BeginSession").is_some() {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos() as u64)
            .unwrap_or_default();
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        return Some(format!(
            "{:08X}-{:04X}-4000-8000-{:012X}",
            started as u32,
            number & 0xFFFF,
            started >> 16
        ));
    }
    header
        .child("Session")
        .and_then(|session| session.attribute("SessionId"))
        .map(str::to_string)
}

fn envelope(session: Option<&str>, body: &str) -> String {
    let mut text = String::from(ENVELOPE);
    if let Some(id) = session {
        text.push_str(&format!(
            r#"<soap:Header><Session xmlns="{XMLA}" SessionId="{}"/></soap:Header>"#,
            escape(id)
        ));
    }
    text.push_str("<soap:Body>");
    text.push_str(body);
    text.push_str("</soap:Body></soap:Envelope>");
    text
}

fn fault(session: Option<&str>, message: &str) -> String {
    let message = escape(message);
    envelope(
        session,
        &format!(
            "<soap:Fault><faultcode>XMLAnalysisError.0xc10e0002</faultcode><faultstring>{message}</faultstring>\
             <detail><Error ErrorCode=\"3238658114\" Description=\"{message}\" Source=\"hawk\" HelpFile=\"\"/></detail></soap:Fault>"
        ),
    )
}

/// The `name` and text of each element of the list at `path` in `method`.
fn list(method: &Element, path: &[&str]) -> Vec<(String, String)> {
    let Some(list) = method.at(path) else { return Vec::new() };
    list.children
        .iter()
        .map(|child| (child.name.clone(), child.text.trim().to_string()))
        .collect()
}

/// The restrictions of a `Discover`: a column may be named more than once, or hold
/// `Value` elements, to allow any of several values.
fn restrictions(method: &Element) -> Vec<(String, Vec<String>)> {
    let mut restrictions: Vec<(String, Vec<String>)> = Vec::new();
    let Some(list) = method.at(&["Restrictions", "RestrictionList"]) else {
        return restrictions;
    };
    for child in &list.children {
        let values: Vec<String> = match child.children.is_empty() {
            true => vec![child.text.trim().to_string()],
            false => child
                .children
                .iter()
                .map(|value| value.text.trim().to_string())
                .collect(),
        };
        match restrictions.iter_mut().find(|(name, _)| *name == child.name) {
            Some((_, held)) => held.extend(values),
            None => restrictions.push((child.name.clone(), values)),
        }
    }
    restrictions
}

fn reply(request: &Element, served: &Served<'_>) -> Result<String> {
    let body = request
        .child("Body")
        .ok_or_else(|| anyhow!("the request has no soap Body"))?;
    let method = body.children.first().ok_or_else(|| anyhow!("the soap Body is empty"))?;
    let properties = list(method, &["Properties", "PropertyList"]);
    let catalog = properties
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Catalog"))
        .map(|(_, value)| value.as_str())
        .filter(|catalog| !catalog.is_empty());
    if let Some(catalog) = catalog {
        if !catalog.eq_ignore_ascii_case(served.catalog) {
            bail!(
                "there is no catalog called {catalog}; this server's is {}",
                served.catalog
            );
        }
    }
    match method.name.as_str() {
        "Discover" => {
            let kind = method
                .child("RequestType")
                .map(|kind| kind.text.trim())
                .unwrap_or_default();
            let restrictions = restrictions(method);
            let rowset = rowsets::discover(&rowsets::Asked {
                kind,
                restrictions: &restrictions,
                catalog: served.catalog,
                cubes: served.cubes,
                facts: served.facts,
            })?;
            Ok(format!(
                r#"<DiscoverResponse xmlns="{XMLA}"><return>{}</return></DiscoverResponse>"#,
                rowset_xml(&rowset)
            ))
        }
        "Execute" => {
            let statement = method
                .at(&["Command", "Statement"])
                .map(|statement| statement.text.trim())
                .unwrap_or_default();
            let root = match statement.is_empty() {
                true => format!(r#"<root xmlns="{XMLA}:empty"/>"#),
                false => eval::execute(statement, served.cubes, served.facts)?,
            };
            Ok(format!(
                r#"<ExecuteResponse xmlns="{XMLA}"><return>{root}</return></ExecuteResponse>"#
            ))
        }
        other => bail!("XMLA has no method called {other}"),
    }
}

/// `rowset` as the `root` of a rowset reply, with the XSD schema of its rows.
fn rowset_xml(rowset: &Rowset) -> String {
    let mut text = format!(
        r#"<root xmlns="{XMLA}:rowset" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">"#
    );
    text.push_str(&format!(
        r#"<xsd:schema targetNamespace="{XMLA}:rowset" xmlns:sql="urn:schemas-microsoft-com:xml-sql" elementFormDefault="qualified">"#
    ));
    text.push_str(r#"<xsd:element name="root"><xsd:complexType><xsd:sequence minOccurs="0" maxOccurs="unbounded"><xsd:element name="row" type="row"/></xsd:sequence></xsd:complexType></xsd:element>"#);
    text.push_str(r#"<xsd:simpleType name="uuid"><xsd:restriction base="xsd:string"><xsd:pattern value="[0-9a-zA-Z]{8}-[0-9a-zA-Z]{4}-[0-9a-zA-Z]{4}-[0-9a-zA-Z]{4}-[0-9a-zA-Z]{12}"/></xsd:restriction></xsd:simpleType>"#);
    text.push_str(r#"<xsd:complexType name="row"><xsd:sequence>"#);
    for (name, kind) in rowset.columns {
        match *kind {
            rowsets::RESTRICTIONS => text.push_str(&format!(
                r#"<xsd:element sql:field="{name}" name="{name}" minOccurs="0" maxOccurs="unbounded"><xsd:complexType><xsd:sequence><xsd:element name="Name" type="xsd:string" sql:field="Name"/><xsd:element name="Type" type="xsd:string" sql:field="Type"/></xsd:sequence></xsd:complexType></xsd:element>"#
            )),
            kind => text.push_str(&format!(
                r#"<xsd:element sql:field="{name}" name="{name}" type="{kind}" minOccurs="0"/>"#
            )),
        }
    }
    text.push_str("</xsd:sequence></xsd:complexType></xsd:schema>");
    for row in &rowset.rows {
        text.push_str("<row>");
        for ((name, kind), value) in rowset.columns.iter().zip(row) {
            match (value, *kind) {
                (Some(value), rowsets::RESTRICTIONS) => text.push_str(value),
                (Some(value), _) => text.push_str(&format!("<{name}>{}</{name}>", escape(value))),
                (None, _) => {}
            }
        }
        text.push_str("</row>");
    }
    text.push_str("</root>");
    text
}
