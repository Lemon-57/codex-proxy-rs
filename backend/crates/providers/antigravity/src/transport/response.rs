//! 去除资源服务响应外层，协议正文与候选完成、用量观测独立处理

use crate::transport::{sent, unwrap_frame};
use bytes::Bytes;
use futures::{Stream, TryStreamExt, future::Either};
use gateway_core::{
    error::{ProviderError, ProviderErrorKind as Kind},
    event::{
        ContentItem, ContentKind, FinishReason, GatewayEvent, ProtocolWireEvent, ProviderEvent,
        ProviderResponseObservation, ProviderResponseTimings, ResponseMeta, TextDelta,
    },
    lifecycle::{CancellationToken, Deadline},
    metering::{ModelPriceOverride, Usage},
    routing::UpstreamModelId,
    upstream::UpstreamTransport,
};
use gateway_protocol::{
    genai::{GENAI_PROTOCOL, GenerateContentObservation, GenerationFinish, primary_text_parts},
    openai::sse::{
        MAX_SSE_EVENT_BUFFER_BYTES, SseError, SseEvent, SseEventDecoder,
        encode_sse_event_with_metadata,
    },
};
use reqwest::Response;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const MAX_PRELUDE_FRAMES: usize = 8;
const MAX_PRELUDE_BYTES: usize = 256 * 1024;
const DEFAULT_PRELUDE_HOLD_LIMIT: Duration = Duration::from_secs(5);

/// 仅 AGY 声明 gzip，解压后的字节继续受各消费方的大小限制和取消约束
pub(super) fn decode(response: Response) -> Response {
    use http_body_util::BodyExt;
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_none_or(|value| value != "gzip")
    {
        return response;
    }
    // 不启用 reqwest 全局 gzip feature，避免 Cargo 特性合并改变其他 Provider 的请求画像
    let response: http::Response<reqwest::Body> = response.into();
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(reqwest::header::CONTENT_ENCODING);
    parts.headers.remove(reqwest::header::CONTENT_LENGTH);
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = tokio_util::io::StreamReader::new(stream);
    let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(reader);
    decoder.multiple_members(true);
    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(decoder));
    http::Response::from_parts(parts, body).into()
}

pub(crate) struct ResponseContext {
    pub(crate) stream: bool,
    pub(crate) model: UpstreamModelId,
    pub(crate) deadline: Deadline,
    pub(crate) cancel: CancellationToken,
    pub(crate) token: String,
    pub(crate) pricing: Option<ModelPriceOverride>,
    pub(crate) started_at: Instant,
}

pub(crate) fn events(
    response: Response,
    context: ResponseContext,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    events_with_prelude_hold_limit(response, context, DEFAULT_PRELUDE_HOLD_LIMIT)
}

pub(crate) fn events_from_upstream(
    response: Response,
    context: ResponseContext,
    upstream_stream: bool,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    if upstream_stream && !context.stream {
        Either::Left(aggregate_upstream_sse(response, context))
    } else {
        Either::Right(super::events(response, context))
    }
}

pub(crate) fn genai_events(
    response: Response,
    context: ResponseContext,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    response_events(
        response,
        context,
        |data| Ok(Bytes::copy_from_slice(data.as_bytes())),
        None,
    )
}

fn aggregate_upstream_sse(
    mut response: Response,
    context: ResponseContext,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    let ResponseContext {
        model,
        deadline,
        cancel,
        token,
        pricing,
        started_at,
        ..
    } = context;
    let headers_ms = elapsed_ms(started_at);
    let http_status = response.status().as_u16();
    let (has_retry_after_header, header_retry_after) =
        super::failure::parse_retry_after_header(response.headers());
    async_stream::try_stream! {
        let mut timings = ProviderResponseTimings { headers_ms: Some(headers_ms), ..Default::default() };
        let observation = ProviderResponseObservation::new(
            UpstreamTransport::new("http").map_err(|_| sent(Kind::ProviderInfrastructureUnavailable))?,
        ).with_status_code(http_status);
        let mut decoder = SseEventDecoder::with_max_event_bytes(MAX_SSE_EVENT_BUFFER_BYTES);
        let mut observed = GenerateContentObservation::default();
        let mut aggregate = GenerateContentAggregate::default();
        let mut frame_count = 0;
        let mut decoded_bytes = 0usize;
        let mut saw_non_placeholder = false;
        let mut latest_usage = None;
        let mut priceable = pricing.is_some();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(sent(Kind::Cancelled)),
                _ = deadline.wait() => Err(sent(Kind::Timeout)),
                result = response.chunk() => result.map_err(|e| sent(Kind::Transport).with_source(e.without_url())),
            }?;
            let eof = chunk.is_none();
            let frames = match chunk {
                Some(bytes) => decoder.push(&bytes),
                None => decoder.finish(),
            }.map_err(|error| match error {
                SseError::BufferExceeded { .. } => sent(Kind::MessageTooBig),
                _ => sent(Kind::Protocol).with_source(error),
            })?;
            for frame in frames {
                let inner = unwrap_frame(&frame.data)?;
                decoded_bytes = decoded_bytes.saturating_add(inner.len());
                if decoded_bytes > MAX_SSE_EVENT_BUFFER_BYTES {
                    Err(sent(Kind::MessageTooBig))?;
                }
                let value: Value = serde_json::from_slice(&inner).map_err(|e| sent(Kind::Protocol).with_source(e))?;
                if value.get("error").is_some_and(Value::is_object) {
                    yield ProviderEvent::observation(observation.clone().with_timings(timings));
                    Err(super::failure::stream_body_error(
                        embedded_error_status(&value),
                        &frame.data,
                        &token,
                        has_retry_after_header,
                        header_retry_after,
                        http_status == 200,
                    ))?;
                }
                frame_count += 1;
                saw_non_placeholder |= !is_pure_placeholder_frame(&value);
                observe_timings(&mut timings, &value, elapsed_ms(started_at));
                priceable &= crate::billing::supports_pricing(&value);
                if let Some(frame_usage) = observed.observe(&value) {
                    latest_usage = Some(usage(frame_usage));
                }
                aggregate.merge(value).ok_or_else(|| sent(Kind::Protocol))?;
            }
            if eof {
                break;
            }
        }
        let observation = observation.with_timings(timings);
        if frame_count == 0 || !saw_non_placeholder {
            yield ProviderEvent::observation(observation.clone());
            if frame_count > 0 {
                Err(super::failure::placeholder_only_eof(frame_count, latest_usage.as_ref()))?;
            }
            Err(sent(Kind::Protocol))?;
        }
        let ending = match observed.finish() {
            Some(ending) => ending,
            None => {
                yield ProviderEvent::observation(observation.clone());
                Err(sent(Kind::Protocol))?
            }
        };
        let value = aggregate.finish();
        let meta = ResponseMeta::new(
            value.get("responseId").and_then(Value::as_str)
                .map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned),
            value.get("modelVersion").and_then(Value::as_str).unwrap_or(model.as_str()),
        );
        let text = primary_text_parts(&value).collect::<String>();
        let bytes = serde_json::to_vec(&value).map_err(|e| sent(Kind::Protocol).with_source(e))?;
        let wire = ProtocolWireEvent::raw_json(GENAI_PROTOCOL, Bytes::from(bytes))
            .map_err(|_| sent(Kind::Protocol))?;
        let mut event = ProviderEvent::wire(wire).with_fact(GatewayEvent::Started(meta.clone()));
        event.attach_observation(observation);
        if !text.is_empty() {
            event = event.with_fact(GatewayEvent::ContentAdded(ContentItem::new(0, ContentKind::Text)))
                .with_fact(GatewayEvent::TextDelta(TextDelta { content_index: 0, text }));
        }
        let calculated_cost = latest_usage.as_ref().filter(|_| priceable)
            .and_then(|usage| crate::billing::calculate(model.as_str(), usage, pricing.as_ref()));
        if let Some(usage) = latest_usage {
            event = event.with_fact(GatewayEvent::Usage(usage));
        }
        yield event;
        if let Some(breakdown) = calculated_cost {
            yield ProviderEvent::canonical(GatewayEvent::CalculatedCost(breakdown.calculated_cost()));
        }
        yield ProviderEvent::canonical(GatewayEvent::Completed(meta.with_finish_reason(finish_reason(ending))));
    }
}

#[derive(Default)]
struct GenerateContentAggregate {
    fields: Map<String, Value>,
    candidates: BTreeMap<u64, Map<String, Value>>,
    saw_candidates: bool,
}

impl GenerateContentAggregate {
    fn merge(&mut self, value: Value) -> Option<()> {
        let Value::Object(fields) = value else {
            return None;
        };
        for (key, field) in fields {
            match key.as_str() {
                "responseId" | "modelVersion" | "createTime" => {
                    if field.as_str().is_some_and(|text| !text.is_empty()) {
                        self.fields.entry(key).or_insert(field);
                    }
                }
                "usageMetadata" => {
                    if let Value::Object(incoming) = field {
                        let target = self
                            .fields
                            .entry(key)
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Some(target_map) = target.as_object_mut() {
                            for (u_key, u_val) in incoming {
                                if !u_val.is_null() {
                                    target_map.insert(u_key, u_val);
                                }
                            }
                        } else {
                            *target = Value::Object(incoming);
                        }
                    }
                }
                "candidates" => match field {
                    Value::Array(candidates) => {
                        self.saw_candidates = true;
                        for candidate in candidates {
                            let Value::Object(candidate) = candidate else {
                                return None;
                            };
                            let index = candidate
                                .get("index")
                                .and_then(Value::as_u64)
                                .unwrap_or_default();
                            merge_candidate(self.candidates.entry(index).or_default(), candidate)?;
                        }
                    }
                    Value::Null => (),
                    _ => return None,
                },
                _ if field.is_null() => (),
                _ => {
                    self.fields.insert(key, field);
                }
            }
        }
        Some(())
    }

    fn finish(mut self) -> Value {
        if self.saw_candidates {
            let candidates = self.candidates.into_values().map(Value::Object).collect();
            self.fields
                .insert("candidates".to_owned(), Value::Array(candidates));
        }
        Value::Object(self.fields)
    }
}

fn merge_candidate(target: &mut Map<String, Value>, fields: Map<String, Value>) -> Option<()> {
    for (key, field) in fields {
        match key.as_str() {
            "content" if field.is_null() => (),
            "content" => {
                let content = target
                    .entry(key)
                    .or_insert_with(|| Value::Object(Map::new()));
                merge_candidate_content(content, field)?;
            }
            "index" if field.is_null() => (),
            "finishReason" if field.as_str() == Some("FINISH_REASON_UNSPECIFIED") => (),
            "finishReason" | "finishMessage" | "safetyRatings" | "citationMetadata"
            | "groundingMetadata" | "urlContextMetadata" | "avgLogprobs" | "logprobsResult"
                if !is_nonempty(&field) => {}
            _ => {
                target.insert(key, field);
            }
        }
    }
    Some(())
}

fn is_nonempty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    }
}

fn merge_candidate_content(target: &mut Value, value: Value) -> Option<()> {
    let (Some(target), Value::Object(fields)) = (target.as_object_mut(), value) else {
        return None;
    };
    target
        .entry("role")
        .or_insert_with(|| Value::String("model".to_owned()));
    for (key, field) in fields {
        match key.as_str() {
            "role" if !field.as_str().is_some_and(|role| !role.is_empty()) => (),
            "parts" if field.is_null() => (),
            "parts" => {
                let Value::Array(parts) = field else {
                    return None;
                };
                let current = target
                    .entry(key)
                    .or_insert_with(|| Value::Array(Vec::new()));
                let current = current.as_array_mut()?;
                for part in parts {
                    merge_part(current, part);
                }
            }
            _ => {
                target.insert(key, field);
            }
        }
    }
    Some(())
}

fn merge_part(parts: &mut Vec<Value>, part: Value) {
    if is_empty_text_part(&part) {
        if parts.is_empty() {
            parts.push(part);
        }
        return;
    }
    if parts.last().is_some_and(is_empty_text_part) {
        parts.pop();
    }
    if let Some(text) = mergeable_text(&part)
        && let Some(previous) = parts.last_mut().and_then(Value::as_object_mut)
    {
        let signature = part.as_object().and_then(nonempty_signature);
        if text.is_empty()
            && part.get("thought").is_none()
            && let Some((key, signature)) = signature
        {
            if nonempty_signature(previous).is_none() {
                set_signature(previous, key, signature);
                return;
            }
        } else if is_text_fields(previous)
            && is_thought(previous.get("thought")) == is_thought(part.get("thought"))
            && !(nonempty_signature(previous)
                .zip(signature)
                .is_some_and(|((_, prev_sig), (_, next_sig))| prev_sig != next_sig))
        {
            if let Some(Value::String(current)) = previous.get_mut("text") {
                current.push_str(text);
            }
            if let Some((key, signature)) = signature {
                set_signature(previous, key, signature);
            }
            return;
        }
    }
    parts.push(part);
}

fn is_empty_text_part(part: &Value) -> bool {
    part.as_object().is_some_and(|fields| {
        fields.len() == 1 && fields.get("text").and_then(Value::as_str) == Some("")
    })
}

fn is_thought(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool) == Some(true)
}

fn is_text_fields(fields: &Map<String, Value>) -> bool {
    fields.get("text").is_some_and(Value::is_string)
        && fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "text" | "thought" | "thoughtSignature" | "thought_signature"
            )
        })
}

fn mergeable_text(part: &Value) -> Option<&str> {
    part.as_object()
        .filter(|fields| is_text_fields(fields))?
        .get("text")?
        .as_str()
}

fn nonempty_signature(fields: &Map<String, Value>) -> Option<(&'static str, &str)> {
    ["thoughtSignature", "thought_signature"]
        .into_iter()
        .find_map(|key| {
            let signature = fields.get(key)?.as_str()?;
            (!signature.is_empty()).then_some((key, signature))
        })
}

fn set_signature(fields: &mut Map<String, Value>, key: &str, signature: &str) {
    fields.remove(if key == "thoughtSignature" {
        "thought_signature"
    } else {
        "thoughtSignature"
    });
    fields.insert(key.to_owned(), Value::String(signature.to_owned()));
}

fn embedded_error_status(value: &Value) -> Option<u16> {
    let code = value.pointer("/error/code")?.as_u64()?;
    u16::try_from(code).ok()
}

pub(crate) fn events_with_prelude_hold_limit(
    response: Response,
    context: ResponseContext,
    prelude_hold_limit: Duration,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    response_events(response, context, unwrap_frame, Some(prelude_hold_limit))
}

fn response_events(
    mut response: Response,
    context: ResponseContext,
    frame_body: fn(&str) -> Result<Bytes, ProviderError>,
    prelude_hold_limit: Option<Duration>,
) -> impl Stream<Item = Result<ProviderEvent, ProviderError>> + Send + 'static {
    let ResponseContext {
        stream,
        model,
        deadline,
        cancel,
        token,
        pricing,
        started_at,
    } = context;
    let headers_ms = elapsed_ms(started_at);
    let (has_retry_after_header, header_retry_after) =
        super::failure::parse_retry_after_header(response.headers());
    async_stream::try_stream! {
        let mut timings = ProviderResponseTimings { headers_ms: Some(headers_ms), ..Default::default() };
        let observation = ProviderResponseObservation::new(
            UpstreamTransport::new("http").map_err(|_| sent(Kind::ProviderInfrastructureUnavailable))?,
        ).with_status_code(response.status().as_u16());
        let mut decoder = SseEventDecoder::with_max_event_bytes(256 * 1024 * 1024);
        let mut json_body = Vec::new();
        let mut observed = GenerateContentObservation::default();
        let mut started = None;
        let mut text_started = false;
        let mut calculated_cost = None;
        let mut latest_usage: Option<Usage> = None;
        let mut priceable = pricing.is_some();
        let mut prelude_released = !stream || prelude_hold_limit.is_none();
        let mut buffered_events: Vec<ProviderEvent> = Vec::new();
        let mut buffered_bytes: usize = 0;
        let mut buffered_frame_count: usize = 0;
        let mut prelude_deadline: Option<tokio::time::Instant> = None;
        loop {
            enum NextStep {
                Chunk(Option<Bytes>),
                FlushPrelude,
            }
            let hold_until = prelude_deadline;
            let step = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(sent(Kind::Cancelled)),
                _ = deadline.wait() => Err(sent(Kind::Timeout)),
                () = async {
                    match hold_until {
                        Some(until) => tokio::time::sleep_until(until).await,
                        None => std::future::pending().await,
                    }
                }, if !prelude_released && !buffered_events.is_empty() => Ok(NextStep::FlushPrelude),
                result = response.chunk() => result
                    .map(NextStep::Chunk)
                    .map_err(|e| sent(Kind::Transport).with_source(e.without_url())),
            }?;
            let chunk = match step {
                NextStep::FlushPrelude => {
                    prelude_released = true;
                    prelude_deadline = None;
                    for pending_event in buffered_events.drain(..) {
                        yield pending_event;
                    }
                    continue;
                }
                NextStep::Chunk(chunk) => chunk,
            };
            let eof = chunk.is_none();
            let frames = if stream {
                match chunk {
                    Some(bytes) => decoder.push(&bytes),
                    None => decoder.finish(),
                }.map_err(|_| sent(Kind::Protocol))?
            } else if let Some(bytes) = chunk {
                if json_body.len().saturating_add(bytes.len()) > MAX_SSE_EVENT_BUFFER_BYTES {
                    Err(sent(Kind::MessageTooBig))?;
                }
                json_body.extend_from_slice(&bytes);
                Vec::new()
            } else {
                let data = String::from_utf8(std::mem::take(&mut json_body))
                    .map_err(|_| sent(Kind::Protocol))?;
                vec![SseEvent { event: None, data, id: None, retry: None }]
            };
            for frame in frames {
                let inner = frame_body(&frame.data)?;
                let value: Value = serde_json::from_slice(&inner).map_err(|_| sent(Kind::Protocol))?;
                if value.get("error").is_some_and(Value::is_object) {
                    if !prelude_released {
                        buffered_events.clear();
                        yield ProviderEvent::observation(observation.clone().with_timings(timings));
                    }
                    Err(super::failure::stream_body_error(
                        embedded_error_status(&value),
                        &frame.data,
                        &token,
                        has_retry_after_header,
                        header_retry_after,
                        stream && response.status().as_u16() == 200,
                    ))?;
                }
                priceable &= crate::billing::supports_pricing(&value);
                if !priceable { calculated_cost = None; }
                let first_frame = started.is_none();
                let meta = started.get_or_insert_with(|| {
                    let id = value.get("responseId").and_then(Value::as_str)
                        .map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);
                    let model = value.get("modelVersion").and_then(Value::as_str).unwrap_or(model.as_str());
                    ResponseMeta::new(id, model)
                });
                let frame_usage = observed.observe(&value).map(usage);
                let text = primary_text_parts(&value).collect::<String>();
                let previous_timings = timings;
                observe_timings(&mut timings, &value, elapsed_ms(started_at));
                let is_placeholder = !prelude_released && is_pure_placeholder_frame(&value);
                let sse_meta_len = frame.event.as_ref().map_or(0, String::len)
                    + frame.id.as_ref().map_or(0, String::len);
                let raw_sse_len;
                let wire = if stream {
                    let data = std::str::from_utf8(&inner).map_err(|_| sent(Kind::Protocol))?;
                    let raw = encode_sse_event_with_metadata(
                        frame.event.as_deref().unwrap_or(""), data, frame.id.as_deref(), frame.retry,
                    );
                    raw_sse_len = raw.len();
                    ProtocolWireEvent::json_with_raw_sse_metadata(
                        GENAI_PROTOCOL, frame.event, value, Bytes::from(raw), frame.id, frame.retry,
                    )
                } else {
                    raw_sse_len = 0;
                    ProtocolWireEvent::raw_json(GENAI_PROTOCOL, inner.clone())
                }.map_err(|_| sent(Kind::Protocol))?;
                let mut event = ProviderEvent::wire(wire);
                if timings != previous_timings {
                    event.attach_observation(observation.clone().with_timings(timings));
                }
                // 首批必须含可交付的协议帧，开始事实随首帧一起提交
                if first_frame {
                    event = event.with_fact(GatewayEvent::Started(meta.clone()));
                }
                // 探测与首输出观测使用通用文本事实，协议正文仍由原生帧完整交付
                if !text.is_empty() {
                    if !text_started {
                        event = event.with_fact(GatewayEvent::ContentAdded(ContentItem::new(
                            0, ContentKind::Text,
                        )));
                        text_started = true;
                    }
                    event = event.with_fact(GatewayEvent::TextDelta(TextDelta {
                        content_index: 0,
                        text,
                    }));
                }
                if let Some(frame_usage) = frame_usage {
                    calculated_cost = if priceable { crate::billing::calculate(model.as_str(), &frame_usage, pricing.as_ref()) } else { None };
                    latest_usage = Some(frame_usage.clone());
                    event = event.with_fact(GatewayEvent::Usage(frame_usage));
                }
                if !prelude_released {
                    // 前导缓冲驻留字节记账：raw SSE + 解包 inner + SSE event/id 元数据
                    // 之和与 MAX_PRELUDE_BYTES（前导缓冲驻留记账阈值，非 SSE 解码器单帧上限）比较
                    let retained_bytes = raw_sse_len
                        .saturating_add(inner.len())
                        .saturating_add(sse_meta_len);
                    let next_bytes = buffered_bytes.saturating_add(retained_bytes);
                    if is_placeholder
                        && let Some(hold_limit) = prelude_hold_limit
                        && buffered_events.len() < MAX_PRELUDE_FRAMES
                        && next_bytes <= MAX_PRELUDE_BYTES
                    {
                        if prelude_deadline.is_none() {
                            prelude_deadline = Some(tokio::time::Instant::now() + hold_limit);
                        }
                        buffered_bytes = next_bytes;
                        buffered_frame_count += 1;
                        buffered_events.push(event);
                        continue;
                    }
                    prelude_released = true;
                    prelude_deadline = None;
                    for pending_event in buffered_events.drain(..) {
                        yield pending_event;
                    }
                }
                yield event;
            }
            if eof {
                break;
            }
        }
        if !prelude_released {
            buffered_events.clear();
            yield ProviderEvent::observation(observation.with_timings(timings));
            if buffered_frame_count > 0 {
                Err(super::failure::placeholder_only_eof(
                    buffered_frame_count,
                    latest_usage.as_ref(),
                ))?;
            }
            Err(sent(Kind::Protocol))?;
        }
        let ending = observed.finish().ok_or_else(|| sent(Kind::Protocol))?;
        let meta = started.ok_or_else(|| sent(Kind::Protocol))?;
        if let Some(breakdown) = calculated_cost {
            yield ProviderEvent::canonical(GatewayEvent::CalculatedCost(breakdown.calculated_cost()));
        }
        yield ProviderEvent::canonical(GatewayEvent::Completed(meta.with_finish_reason(finish_reason(ending))));
    }
}

/// 严格正向判定无业务载荷且无终止依据的纯占位前导帧
/// 任何未知字段、非空文本（含思考）、工具调用、媒体/代码、引用/联网元数据、
/// 安全阻断或显式 finishReason 均返回 false 并立即释放交付
fn is_pure_placeholder_frame(value: &Value) -> bool {
    if gateway_protocol::genai::has_finish_signal(value) {
        return false;
    }
    let Some(root) = value.as_object() else {
        return false;
    };
    for (key, field) in root {
        // 先按白名单匹配字段名：任何未知字段名（即使值为 null）一律立即释放，
        // 仅白名单内的已知字段才允许 null 或对应空占位值
        match key.as_str() {
            "responseId" | "modelVersion" | "createTime" => {
                if !field.is_null() && !field.is_string() {
                    return false;
                }
            }
            "usageMetadata" => {
                if !field.is_null() && !field.is_object() {
                    return false;
                }
            }
            "promptFeedback" => {
                if field.is_null() {
                    continue;
                }
                let Some(feedback) = field.as_object() else {
                    return false;
                };
                for (fb_key, fb_val) in feedback {
                    match fb_key.as_str() {
                        "blockReason" => {
                            if fb_val.is_null() {
                                continue;
                            }
                            let Some(reason) = fb_val.as_str() else {
                                return false;
                            };
                            if !matches!(
                                reason,
                                "" | "BLOCK_REASON_UNSPECIFIED" | "BLOCKED_REASON_UNSPECIFIED"
                            ) {
                                return false;
                            }
                        }
                        "safetyRatings" => {
                            if !fb_val.is_null() && !fb_val.is_array() {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
            }
            "candidates" => {
                if field.is_null() {
                    continue;
                }
                let Some(candidates) = field.as_array() else {
                    return false;
                };
                for candidate in candidates {
                    if !is_pure_placeholder_candidate(candidate) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn is_pure_placeholder_candidate(candidate: &Value) -> bool {
    let Some(obj) = candidate.as_object() else {
        return false;
    };
    for (key, value) in obj {
        match key.as_str() {
            "index" => {
                if !value.is_null() && !value.is_u64() {
                    return false;
                }
            }
            "safetyRatings" => {
                if !value.is_null() && !value.is_array() {
                    return false;
                }
            }
            "finishReason" => {
                if value.is_null() {
                    continue;
                }
                let Some(reason) = value.as_str() else {
                    return false;
                };
                if !matches!(reason, "" | "FINISH_REASON_UNSPECIFIED") {
                    return false;
                }
            }
            "content" => {
                if value.is_null() {
                    continue;
                }
                let Some(content) = value.as_object() else {
                    return false;
                };
                for (c_key, c_val) in content {
                    match c_key.as_str() {
                        "role" => {
                            if !c_val.is_null() && !c_val.is_string() {
                                return false;
                            }
                        }
                        "parts" => {
                            if c_val.is_null() {
                                continue;
                            }
                            let Some(parts) = c_val.as_array() else {
                                return false;
                            };
                            for part in parts {
                                if !is_pure_placeholder_part(part) {
                                    return false;
                                }
                            }
                        }
                        _ => return false,
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn is_pure_placeholder_part(part: &Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    for (key, value) in obj {
        match key.as_str() {
            "text" => {
                if value.is_null() {
                    continue;
                }
                if value.as_str() != Some("") {
                    return false;
                }
            }
            "thought" => {
                if !value.is_null() && !value.is_boolean() {
                    return false;
                }
            }
            "thoughtSignature" | "thought_signature" => {
                if !value.is_null() && !value.is_string() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn observe_timings(timings: &mut ProviderResponseTimings, frame: &Value, elapsed: u64) {
    timings.first_event_ms.get_or_insert(elapsed);
    for part in frame
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|candidate| {
            candidate
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                == 0
        })
        .filter_map(|candidate| {
            candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
        })
        .flatten()
    {
        // 空占位、签名及用量帧不算首字，工具调用本身属于可交付输出
        if part
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
        {
            let first = if part.get("thought").and_then(Value::as_bool) == Some(true) {
                &mut timings.first_reasoning_ms
            } else {
                &mut timings.first_text_ms
            };
            first.get_or_insert(elapsed);
            timings.first_token_ms.get_or_insert(elapsed);
        } else if part.get("functionCall").is_some_and(Value::is_object) {
            timings.first_token_ms.get_or_insert(elapsed);
        }
    }
}

fn usage(facts: &gateway_protocol::genai::UsageMetadata) -> Usage {
    let mut usage = Usage::new();
    usage.input_tokens = facts.input_tokens();
    usage.cached_input_tokens = facts.cached;
    usage.output_tokens = facts.output_tokens();
    usage.reasoning_output_tokens = facts.thoughts;
    usage.total_tokens = facts.total;
    usage.image_input_tokens = facts.image_input_tokens();
    usage.image_output_tokens = facts.candidate_image;
    usage
}

fn finish_reason(ending: GenerationFinish<'_>) -> FinishReason {
    match ending {
        GenerationFinish::Blocked => FinishReason::ContentFilter,
        GenerationFinish::Candidate {
            reason: "MAX_TOKENS",
            ..
        } => FinishReason::Length,
        GenerationFinish::Candidate {
            reason: "STOP" | "OTHER",
            tool_call: true,
        } => FinishReason::ToolCall,
        GenerationFinish::Candidate { reason: "STOP", .. } => FinishReason::Stop,
        GenerationFinish::Candidate {
            reason: "SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "RECITATION",
            ..
        } => FinishReason::ContentFilter,
        _ => FinishReason::Other,
    }
}
