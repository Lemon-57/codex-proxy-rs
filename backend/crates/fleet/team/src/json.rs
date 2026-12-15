//! JSON 文档的无 panic 读写助手；语义对齐原 JavaScript 的取值习惯

use serde_json::{Map, Value};

pub(crate) type Obj = Map<String, Value>;

static NULL: Value = Value::Null;

/// `v[key]`；任何一层不是对象时返回 Null
pub(crate) fn at<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&NULL)
}

/// 字符串字段原值；缺失或非字符串为 ""
pub(crate) fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    at(v, key).as_str().unwrap_or("")
}

/// 等同 `String(x ?? '').trim()`：字符串、数字、布尔转成文本并去掉首尾空白；其它为 ""
pub(crate) fn text_of(v: &Value) -> String {
    match v {
        Value::String(value) => value.trim().to_owned(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

/// `text_of(v[key])`
pub(crate) fn text(v: &Value, key: &str) -> String {
    text_of(at(v, key))
}

/// 等同 `String(x || '').trim().toLowerCase()`；用于邮箱与 ID 的比较
pub(crate) fn lower(value: &str) -> String {
    value.trim().to_lowercase()
}

/// `lower(text(v, key))`
pub(crate) fn lower_at(v: &Value, key: &str) -> String {
    text(v, key).to_lowercase()
}

/// 等同 `Number(x)` 且 `Number.isFinite`：数字或可解析为数字的字符串
pub(crate) fn num_of(v: &Value) -> Option<f64> {
    let number = match v {
        Value::Number(value) => value.as_f64(),
        Value::String(value) if !value.trim().is_empty() => value.trim().parse::<f64>().ok(),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        _ => None,
    }?;
    number.is_finite().then_some(number)
}

/// `num_of(v[key])`
pub(crate) fn num(v: &Value, key: &str) -> Option<f64> {
    num_of(at(v, key))
}

/// 向零取整后的整数；超出范围时夹到边界
pub(crate) fn int(v: &Value, key: &str) -> Option<i64> {
    num(v, key).map(|value| {
        let truncated = value.trunc();
        if truncated >= 9.0e18 {
            i64::MAX
        } else if truncated <= -9.0e18 {
            i64::MIN
        } else {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "已在上面夹到 i64 可表示范围"
            )]
            let value = truncated as i64;
            value
        }
    })
}

/// JavaScript 真值判断
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `truthy(v[key])`
pub(crate) fn flag(v: &Value, key: &str) -> bool {
    truthy(at(v, key))
}

/// 数组字段；缺失或非数组为空切片
pub(crate) fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    at(v, key).as_array().map_or(&[], Vec::as_slice)
}

/// 写入字段；目标不是对象时先替换为空对象
pub(crate) fn set(target: &mut Value, key: &str, value: Value) {
    object_of(target).insert(key.to_owned(), value);
}

/// 删除字段并返回原值
pub(crate) fn del(target: &mut Value, key: &str) -> Option<Value> {
    target.as_object_mut().and_then(|object| object.remove(key))
}

/// 把值当作对象取可变引用；不是对象时先替换为空对象
pub(crate) fn object_of(target: &mut Value) -> &mut Obj {
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    match target {
        Value::Object(object) => object,
        // 上面已保证是对象；此分支不可达，但不使用 unreachable! 以免发布版 abort
        _ => empty_object(),
    }
}

fn empty_object() -> &'static mut Obj {
    Box::leak(Box::new(Map::new()))
}

/// 取或建子对象 `target[key]`
pub(crate) fn object_at<'a>(target: &'a mut Value, key: &str) -> &'a mut Obj {
    let entry = object_of(target)
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    object_of(entry)
}

/// 取或建子数组 `target[key]`
pub(crate) fn array_at<'a>(target: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    let entry = object_of(target)
        .entry(key.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !entry.is_array() {
        *entry = Value::Array(Vec::new());
    }
    match entry {
        Value::Array(items) => items,
        _ => Box::leak(Box::new(Vec::new())),
    }
}

/// 等同 `new Date().toISOString()`
pub(crate) fn now_iso() -> String {
    iso_from_ms(now_ms())
}

/// 等同 `Date.now()`
pub(crate) fn now_ms() -> i64 {
    i64::try_from(gateway_fleet_kit::now_ms()).unwrap_or(i64::MAX)
}

/// 等同 `Date.parse(text)`；无法解析为 None
pub(crate) fn parse_ms(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .map(|time| time.timestamp_millis())
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|time| time.and_utc().timestamp_millis())
        })
}

/// `parse_ms(text(v, key))`
pub(crate) fn ms_at(v: &Value, key: &str) -> Option<i64> {
    parse_ms(&text(v, key))
}

/// 毫秒时间戳转 ISO 8601（UTC，毫秒精度，`Z` 结尾）
pub(crate) fn iso_from_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 新的随机标识
pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 失败结果对象 `{ok:false,status,code,message}`
pub(crate) fn fail(status: u16, code: &str, message: &str) -> Value {
    serde_json::json!({ "ok": false, "status": status, "code": code, "message": message })
}

/// 结果对象是否成功：`result.ok === true`
pub(crate) fn ok(result: &Value) -> bool {
    at(result, "ok").as_bool() == Some(true)
}

/// 结果对象里的 HTTP 状态；缺失为 0
pub(crate) fn status(result: &Value) -> u16 {
    int(result, "status")
        .and_then(|value| u16::try_from(value).ok())
        .unwrap_or(0)
}
