//! serde_json 对象字段的安全写入，避免下标赋值在非对象时 panic

use serde_json::Value;

/// 仅当值为对象时写入字段；非对象保持不变
pub(crate) fn set(value: &mut Value, key: &str, item: Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert(key.to_owned(), item);
    }
}
