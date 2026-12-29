use std::future::Future;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::process::Command;

use super::manifest::{build_prefetch_ytdlp_args, parse_ytdlp_manifest_bytes};
use super::PrefetchError;
use crate::mpv::manifest_cache::{IpcManifestPayload, PrefetchKey, PrefetchedManifest};

/// CDN エッジホストの OS DNS キャッシュ事前ウォーム上限時間。
const DNS_PREWARM_TIMEOUT: Duration = Duration::from_secs(2);
/// 先読み `yt-dlp` 子プロセスの全体タイムアウト下限・上限。
const PREFETCH_PROCESS_TIMEOUT_FLOOR: Duration = Duration::from_secs(30);
const PREFETCH_PROCESS_TIMEOUT_CEIL: Duration = Duration::from_secs(90);

fn extract_host_from_https_url(url: &str) -> Option<String> {
    let rest = if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        &url[8..]
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.starts_with('[') {
        // IPv6 リテラルは DNS 解決不要
        return None;
    }
    let host = host_port.split(':').next()?.trim().trim_end_matches('.');
    if host.is_empty() || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// 解決済みマニフェストの CDN ホスト（最大 2 件）を重複除外で抽出する。
pub(super) fn collect_manifest_dns_hosts(manifest: &IpcManifestPayload) -> [Option<String>; 2] {
    let mut hosts: [Option<String>; 2] = [None, None];
    let mut len = 0;
    for url in [
        Some(manifest.video.url.as_str()),
        manifest.audio.as_ref().map(|a| a.url.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(host) = extract_host_from_https_url(url) {
            let duplicate = hosts[..len]
                .iter()
                .any(|existing| existing.as_deref() == Some(host.as_str()));
            if !duplicate && len < hosts.len() {
                hosts[len] = Some(host);
                len += 1;
            }
        }
    }
    hosts
}

pub(super) async fn prewarm_hosts_with<F, Fut>(hosts: [Option<String>; 2], lookup: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = ()>,
{
    let [first, second] = hosts;
    let resolve_one = |host: Option<String>| {
        let lookup = &lookup;
        async move {
            if let Some(host) = host {
                let _ = tokio::time::timeout(DNS_PREWARM_TIMEOUT, lookup(host)).await;
            }
        }
    };
    tokio::join!(resolve_one(first), resolve_one(second));
}

/// 解決済みマニフェストの CDN ホスト（最大 2 件）に対して OS DNS キャッシュを 1 回だけ並列事前ウォームする。
/// ソケット接続やアドレス保持は一切行わない。
pub(crate) async fn prewarm_manifest_dns(manifest: &IpcManifestPayload) {
    let hosts = collect_manifest_dns_hosts(manifest);
    prewarm_hosts_with(hosts, |host| async move {
        let _ = tokio::net::lookup_host((host.as_str(), 443)).await;
    })
    .await;
}

/// `yt-dlp` の標準エラー出力に HTTP 429 / レート制限が含まれるか判定する。
pub(super) fn is_ytdlp_rate_limited_stderr(stderr: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    lower.contains("http error 429")
        || lower.contains("429: too many requests")
        || lower.contains("too many requests")
}

/// 本番用の先読み `yt-dlp` 実行とマニフェスト解決＋DNS 事前ウォーム。
pub(crate) async fn resolve_manifest_for_prefetch(
    key: PrefetchKey,
    network_timeout_ms: u64,
) -> Result<PrefetchedManifest, PrefetchError> {
    let args = build_prefetch_ytdlp_args(&key, network_timeout_ms);
    let mut cmd = Command::new(&key.ytdlp_program);
    cmd.args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::util::CREATE_NO_WINDOW);

    let process_timeout = if network_timeout_ms > 0 {
        Duration::from_millis(network_timeout_ms.saturating_mul(2)).clamp(
            PREFETCH_PROCESS_TIMEOUT_FLOOR,
            PREFETCH_PROCESS_TIMEOUT_CEIL,
        )
    } else {
        Duration::from_secs(60)
    };

    let output = tokio::time::timeout(
        process_timeout,
        crate::util::job_object::output_in_job(&mut cmd),
    )
    .await
    .map_err(|_| PrefetchError::Timeout)?
    .map_err(|e| PrefetchError::Spawn(e.to_string()))?;

    if !output.status.success() {
        if is_ytdlp_rate_limited_stderr(&output.stderr) {
            return Err(PrefetchError::RateLimited);
        }
        return Err(PrefetchError::Exit(output.status.code().unwrap_or(-1)));
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let prefetched = parse_ytdlp_manifest_bytes(&output.stdout, now_unix, Instant::now(), false)?;
    prewarm_manifest_dns(&prefetched.manifest).await;
    Ok(prefetched)
}
