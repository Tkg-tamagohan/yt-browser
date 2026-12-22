use cpal::traits::{DeviceTrait, HostTrait};
use cpal::SampleFormat;

use crate::error::YtbError;
use crate::model::{AudioSpec, OutputSampleFormat};

fn supported_output_sample_format(format: SampleFormat) -> Option<OutputSampleFormat> {
    match format {
        SampleFormat::F32 => Some(OutputSampleFormat::F32),
        SampleFormat::I16 => Some(OutputSampleFormat::I16),
        SampleFormat::U16 => Some(OutputSampleFormat::U16),
        SampleFormat::I32 => Some(OutputSampleFormat::I32),
        _ => None,
    }
}

pub(super) fn output_config_for_device(
    device: &cpal::Device,
) -> Result<(AudioSpec, OutputSampleFormat), YtbError> {
    let default = device.default_output_config().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力形式を取得できません: {error}"))
    })?;
    if let Some(sample_format) = supported_output_sample_format(default.sample_format()) {
        return Ok((
            AudioSpec {
                sample_rate: default.sample_rate(),
                channels: default.channels(),
            },
            sample_format,
        ));
    }
    let configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|error| {
            YtbError::InvalidInput(format!("対応音声出力形式を列挙できません: {error}"))
        })?
        .filter_map(|range| {
            supported_output_sample_format(range.sample_format()).map(|fmt| (range, fmt))
        })
        .collect();
    // 48 kHz / 2ch に互換な構成を優先し、高レート DAC での 192〜384 kHz 強制アップサンプルを回避する。
    let preferred_rate = 48_000_u32;
    configs
        .iter()
        .find(|(range, _)| {
            range.channels() == 2
                && range.min_sample_rate() <= preferred_rate
                && preferred_rate <= range.max_sample_rate()
        })
        .or_else(|| configs.iter().find(|(range, _)| range.channels() == 2))
        .or_else(|| configs.first())
        .map(|(range, sample_format)| {
            let clamped = preferred_rate.clamp(range.min_sample_rate(), range.max_sample_rate());
            let config = range.with_sample_rate(clamped);
            (
                AudioSpec {
                    sample_rate: config.sample_rate(),
                    channels: config.channels(),
                },
                *sample_format,
            )
        })
        .ok_or_else(|| {
            YtbError::InvalidInput("対応している音声出力 sample format がありません".to_string())
        })
}

#[cfg(any(windows, test))]
fn strip_wasapi_endpoint_prefix(endpoint_id: &str) -> &str {
    endpoint_id
        .strip_prefix("{0.0.0.00000000}.")
        .unwrap_or(endpoint_id)
}

#[cfg(test)]
pub(super) fn wasapi_mpv_device_name(endpoint_id: &str) -> String {
    format!("wasapi/{}", strip_wasapi_endpoint_prefix(endpoint_id))
}

fn sanitize_audio_device_text(value: &str) -> String {
    value
        .replace('\'', "_")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

fn device_identity_parts(device: &cpal::Device) -> Option<(String, String)> {
    let id = device.id().ok()?;
    let raw = id.id();
    #[cfg(windows)]
    let raw = if id.host() == cpal::HostId::Wasapi {
        strip_wasapi_endpoint_prefix(raw)
    } else {
        raw
    };
    if raw.is_empty() {
        None
    } else {
        Some((id.host().to_string(), raw.to_string()))
    }
}

pub(super) fn backend_device_name(host: &str, raw: &str) -> String {
    sanitize_audio_device_text(&format!("{host}/{raw}"))
}

/// mpv の `audio-device` 値に合わせた一意なデバイス名。
/// WASAPI では `wasapi/{guid}`、ALSA 等では `<host>/<device-id>` を使う。
pub(super) fn output_device_name(device: &cpal::Device) -> String {
    if let Some((host, raw)) = device_identity_parts(device) {
        return backend_device_name(&host, &raw);
    }
    sanitize_audio_device_text(&device.to_string())
}

fn output_device_matches(device: &cpal::Device, device_name: &str) -> bool {
    let canonical = output_device_name(device);
    if device_name == canonical
        || device_name == device.to_string()
        || device_name == sanitize_audio_device_text(&device.to_string())
    {
        return true;
    }
    if let Some((host, raw)) = device_identity_parts(device) {
        let prefixed = format!("{host}/{raw}");
        if device_name.eq_ignore_ascii_case(&prefixed) || device_name.eq_ignore_ascii_case(&raw) {
            return true;
        }
        if let Some((requested_host, requested_raw)) = device_name.split_once('/') {
            return requested_host.eq_ignore_ascii_case(&host)
                && requested_raw.eq_ignore_ascii_case(&raw);
        }
    }
    false
}

pub(super) fn output_device_description(device: &cpal::Device) -> String {
    let description = device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| device.to_string());
    sanitize_audio_device_text(&description)
}

pub(super) fn find_output_device(device_name: &str) -> Result<cpal::Device, YtbError> {
    let host = cpal::default_host();
    let mut devices = host.output_devices().map_err(|error| {
        YtbError::InvalidInput(format!("音声出力デバイスを列挙できません: {error}"))
    })?;
    devices
        .find(|device| output_device_matches(device, device_name))
        .ok_or_else(|| {
            YtbError::InvalidInput(format!("音声出力デバイスが見つかりません: {device_name}"))
        })
}
