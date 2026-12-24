//! Just enough XML property list writing for launchd job definitions.

use std::collections::BTreeMap;

pub type Dictionary = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
	Boolean(bool),
	Integer(i64),
	String(String),
	Array(Vec<Value>),
}

impl From<bool> for Value {
	fn from(value: bool) -> Self {
		Value::Boolean(value)
	}
}

impl From<i64> for Value {
	fn from(value: i64) -> Self {
		Value::Integer(value)
	}
}

impl From<&str> for Value {
	fn from(value: &str) -> Self {
		Value::String(value.to_string())
	}
}

impl From<String> for Value {
	fn from(value: String) -> Self {
		Value::String(value)
	}
}

/// XML 1.0 has no way to write most C0 control characters, even escaped. DEL and the C1
/// controls are legal, but are refused along with them.
pub fn is_representable(string: &str) -> bool {
	!string.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

pub fn document(root: &Dictionary) -> String {
	let mut xml = String::from(concat!(
		r#"<?xml version="1.0" encoding="UTF-8"?>"#,
		"\n",
		r#"<plist version="1.0">"#,
		"\n",
	));
	write_dictionary(&mut xml, root);
	xml.push_str("\n</plist>\n");
	xml
}

fn write_value(xml: &mut String, value: &Value) {
	match value {
		Value::Boolean(true) => xml.push_str("<true/>"),
		Value::Boolean(false) => xml.push_str("<false/>"),
		Value::Integer(integer) => {
			xml.push_str("<integer>");
			xml.push_str(&integer.to_string());
			xml.push_str("</integer>");
		},
		Value::String(string) => write_text(xml, "string", string),
		Value::Array(values) => {
			xml.push_str("<array>");
			values.iter().for_each(|value| write_value(xml, value));
			xml.push_str("</array>");
		},
	}
}

fn write_dictionary(xml: &mut String, dictionary: &Dictionary) {
	xml.push_str("<dict>");
	for (key, value) in dictionary {
		write_text(xml, "key", key);
		write_value(xml, value);
	}
	xml.push_str("</dict>");
}

fn write_text(xml: &mut String, tag: &str, text: &str) {
	// Callers turn these away with a better message than we could give.
	debug_assert!(is_representable(text), "{text:?} can't be written to a plist");
	xml.push('<');
	xml.push_str(tag);
	xml.push('>');
	for c in text.chars() {
		match c {
			'&' => xml.push_str("&amp;"),
			'<' => xml.push_str("&lt;"),
			'>' => xml.push_str("&gt;"),
			// A literal CR would be normalized to LF by the XML parser.
			'\r' => xml.push_str("&#13;"),
			_ => xml.push(c),
		}
	}
	xml.push_str("</");
	xml.push_str(tag);
	xml.push('>');
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn escapes_markup() {
		let root = Dictionary::from([("a<b".to_string(), Value::from("c&d>e\r"))]);
		assert!(document(&root).contains("<dict><key>a&lt;b</key><string>c&amp;d&gt;e&#13;</string></dict>"));
	}

	#[test]
	fn rejects_control_characters() {
		assert!(is_representable("tab\tand newline\n"));
		assert!(!is_representable("bell\x07"));
		assert!(!is_representable("nul\0"));
	}
}
