//! Cloud Code 线协议兼容选项与上游强制 SSE 判定

use serde_json::value::RawValue;

use super::{GenerateMode, json::Fields};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WireCompatOptions {
    pub(crate) force_upstream_sse: bool,
    pub(crate) normalize_wire_format: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GenerateRequestOptions<'a> {
    pub(crate) compat: WireCompatOptions,
    pub(crate) session_id: Option<&'a str>,
    pub(crate) default_max_output_tokens: Option<u64>,
    pub(crate) is_diagnostic_probe: bool,
}

pub(crate) fn should_force_upstream_sse(
    mode: GenerateMode,
    model: &str,
    body: &[u8],
    options: GenerateRequestOptions<'_>,
) -> bool {
    if !options.compat.force_upstream_sse || options.is_diagnostic_probe {
        return false;
    }
    if !matches!(
        mode,
        GenerateMode::Json | GenerateMode::Chat { stream: false }
    ) {
        return false;
    }
    let lower_model = model.to_ascii_lowercase();
    if lower_model.contains("image")
        || lower_model.contains("imagen")
        || lower_model.contains("audio")
        || lower_model.contains("tts")
    {
        return false;
    }
    let Ok(Fields(request)) = serde_json::from_slice(body) else {
        return true;
    };
    for (section, raw_section) in request {
        match section.as_str() {
            "generationConfig" | "generation_config" => {
                let Ok(Fields(config)) = serde_json::from_str::<Fields<'_>>(raw_section.get())
                else {
                    continue;
                };
                if config.into_iter().any(|(key, value)| match key.as_str() {
                    "imageConfig" | "image_config" | "speechConfig" | "speech_config" => true,
                    "responseModalities" | "response_modalities" => is_multimedia(value),
                    _ => false,
                }) {
                    return false;
                }
            }
            "toolConfig" | "tool_config" => {
                if requests_streaming_tool_args(raw_section) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn is_multimedia(value: &RawValue) -> bool {
    serde_json::from_str::<Vec<&RawValue>>(value.get())
        .ok()
        .is_some_and(|modalities| {
            modalities
                .into_iter()
                .filter_map(|modality| serde_json::from_str::<String>(modality.get()).ok())
                .any(|modality| {
                    modality.eq_ignore_ascii_case("IMAGE") || modality.eq_ignore_ascii_case("AUDIO")
                })
        })
}

fn requests_streaming_tool_args(raw_tool_config: &RawValue) -> bool {
    let Ok(Fields(entries)) = serde_json::from_str::<Fields<'_>>(raw_tool_config.get()) else {
        return false;
    };
    entries
        .into_iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "functionCallingConfig" | "function_calling_config"
            )
        })
        .filter_map(|(_, val)| serde_json::from_str::<Fields<'_>>(val.get()).ok())
        .flat_map(|Fields(cfg)| cfg)
        .any(|(key, val)| {
            matches!(
                key.as_str(),
                "streamFunctionCallArguments" | "stream_function_call_arguments"
            ) && val.get().trim() == "true"
        })
}
