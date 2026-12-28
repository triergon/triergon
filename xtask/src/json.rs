pub use triergon_harness_test_support::json::*;

/// A named string field in a JSON object.
pub(crate) fn string_field<'a>(object: &'a Value, name: &str) -> Option<&'a str> {
    object.get(name).and_then(Value::as_str)
}

/// The elements of a named array field; none when it is absent or not an array.
pub(crate) fn items<'a>(object: &'a Value, name: &str) -> &'a [Value] {
    object
        .get(name)
        .and_then(Value::as_array)
        .unwrap_or_default()
}

/// A copy of a named field; null when it is absent.
pub(crate) fn or_null(object: &Value, name: &str) -> Value {
    object.get(name).cloned().unwrap_or(Value::Null)
}
