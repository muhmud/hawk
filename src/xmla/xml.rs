//! The XML that XMLA reads and writes: a request as a tree of elements, and text
//! escaped for a reply.

use anyhow::{anyhow, bail, Result};
use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

/// An element of a request, by its name without a namespace prefix.
#[derive(Debug, Default)]
pub struct Element {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Element>,
    pub text: String,
}

/// `name` without its namespace prefix, e.g. `Envelope` for `soap:Envelope`.
fn local(name: &str) -> String {
    match name.rsplit_once(':') {
        Some((_, local)) => local.to_string(),
        None => name.to_string(),
    }
}

impl Element {
    fn new(start: &BytesStart) -> Result<Element> {
        let mut attributes = Vec::new();
        for attribute in start.attributes() {
            let attribute = attribute?;
            attributes.push((local(attribute.key.as_ref()), unescape(&attribute.value)?.into_owned()));
        }
        Ok(Element {
            name: local(start.name().as_ref()),
            attributes,
            ..Element::default()
        })
    }

    /// The first child called `name`, ignoring case.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name.eq_ignore_ascii_case(name))
    }

    /// The element at the end of `path`, a child called each name in turn.
    pub fn at(&self, path: &[&str]) -> Option<&Element> {
        path.iter().try_fold(self, |element, name| element.child(name))
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The root element of `text`.
pub fn parse(text: &str) -> Result<Element> {
    let mut reader = Reader::from_str(text);
    // The open elements, the innermost last. The first holds the root.
    let mut open = vec![Element::default()];
    let close = |open: &mut Vec<Element>| {
        let element = open.pop().expect("an element is open");
        open.last_mut().expect("the document is open").children.push(element);
    };
    loop {
        match reader.read_event()? {
            Event::Start(start) => open.push(Element::new(&start)?),
            Event::Empty(start) => {
                open.push(Element::new(&start)?);
                close(&mut open);
            }
            Event::End(_) if open.len() > 1 => close(&mut open),
            Event::Text(text) => open.last_mut().expect("the document is open").text.push_str(&text),
            Event::CData(text) => open.last_mut().expect("the document is open").text.push_str(&text),
            Event::GeneralRef(name) => {
                let entity = format!("&{};", &*name);
                let text = unescape(&entity).map_err(|error| anyhow!("{entity}: {error}"))?;
                open.last_mut().expect("the document is open").text.push_str(&text);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    match open.pop() {
        Some(mut document) if open.is_empty() && !document.children.is_empty() => Ok(document.children.remove(0)),
        Some(_) if open.is_empty() => bail!("the request has no element"),
        _ => bail!("an element of the request is not closed"),
    }
}

/// `text` with the characters that XML gives a meaning escaped.
pub fn escape(text: &str) -> String {
    quick_xml::escape::escape(text).into_owned()
}
