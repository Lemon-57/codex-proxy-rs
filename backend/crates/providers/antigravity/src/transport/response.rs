//! 去除资源服务响应外层，协议正文与候选完成、用量观测独立处理

use crate::transport::{sent, unwrap_frame};
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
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
        MAX_SSE_EVENT_BUFFER_BYTES, SseEvent, SseEventDecoder, encode_sse_event_with_metadata,
    },
};
use reqwest::Response;
use serde_json::Value;
use std::time::{Duration, Instant};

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

pub(crate) fn events_with_prelude_hold_limit(
    mut response: Response,
    context: ResponseContext,
    prelude_hold_limit: Duration,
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
        let mut prelude_released = !stream;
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
                let inner = unwrap_frame(&frame.data)?;
                let value: Value = serde_json::from_slice(&inner).map_err(|_| sent(Kind::Protocol))?;
                if value.get("error").is_some_and(Value::is_object) {
                    if !prelude_released {
                        buffered_events.clear();
                        yield ProviderEvent::observation(observation.clone().with_timings(timings));
                    }
                    let status = value
                        .get("error")
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_u64)
                        .and_then(|code| u16::try_from(code).ok());
                    Err(super::failure::body_error(
                        status,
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
                        && buffered_events.len() < MAX_PRELUDE_FRAMES
                        && next_bytes <= MAX_PRELUDE_BYTES
                    {
                        if prelude_deadline.is_none() {
                            prelude_deadline = Some(tokio::time::Instant::now() + prelude_hold_limit);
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
