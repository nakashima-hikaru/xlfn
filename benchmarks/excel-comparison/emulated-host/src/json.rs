//! A minimal JSON value and serializer for the host's single output record.

use std::collections::BTreeMap;
use std::fmt::Write;

pub enum Json {
    Number(f64),
    Integer(i64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn object<K: Into<String>>(entries: impl IntoIterator<Item = (K, Json)>) -> Self {
        Self::Object(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    pub fn counts<K: ToString>(counts: &BTreeMap<K, u64>) -> Self {
        Self::Object(
            counts
                .iter()
                .map(|(key, &count)| (key.to_string(), Self::Integer(count as i64)))
                .collect(),
        )
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            // Non-finite values have no JSON representation.
            Self::Number(value) if !value.is_finite() => out.push_str("null"),
            Self::Number(value) => {
                let _ = write!(out, "{value:?}");
            }
            Self::Integer(value) => {
                let _ = write!(out, "{value}");
            }
            Self::String(text) => write_string(out, text),
            Self::Array(values) => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    value.write(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_string(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if u32::from(control) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::Json;

    #[test]
    fn renders_escaped_nested_values() {
        let value = Json::object([
            ("path", Json::String("C:\\a \"b\"\n\u{1}日".into())),
            ("seconds", Json::Number(0.000_125)),
            ("whole", Json::Number(2.0)),
            ("bad", Json::Number(f64::NAN)),
            (
                "list",
                Json::Array(vec![Json::Integer(-3), Json::String(String::new())]),
            ),
        ]);
        assert_eq!(
            value.render(),
            r#"{"path":"C:\\a \"b\"\n\u0001日","seconds":0.000125,"whole":2.0,"bad":null,"list":[-3,""]}"#
        );
    }
}
