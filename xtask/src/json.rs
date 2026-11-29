pub use triergon_harness_test_support::json::*;

/// A named string field in a JSON object.
pub(crate) fn string_field<'a>(object: &'a Value, name: &str) -> Option<&'a str> {
    object.get(name).and_then(Value::as_str)
}
