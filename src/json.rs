//! Lenient accessors for Discord's JSON. A missing or mistyped field reads as
//! empty instead of failing, since Discord omits fields freely.

use serde_json::Value;

pub(crate) trait ValueExt {
    /// The string value, or `""`.
    fn string(&self) -> String;
    /// The string value, if this is a string.
    fn opt_string(&self) -> Option<String>;
    /// The array elements, or none.
    fn items(&self) -> std::slice::Iter<'_, Value>;
    /// A snowflake ID (sent as a string) as a number, or 0.
    fn snowflake(&self) -> u64;
}

impl ValueExt for Value {
    fn string(&self) -> String {
        self.as_str().unwrap_or_default().to_owned()
    }

    fn opt_string(&self) -> Option<String> {
        self.as_str().map(str::to_owned)
    }

    fn items(&self) -> std::slice::Iter<'_, Value> {
        self.as_array().map_or_default(|a| a.iter())
    }

    fn snowflake(&self) -> u64 {
        self.as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
    }
}
