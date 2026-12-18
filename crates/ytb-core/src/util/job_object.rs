//! Windows における管理対象子プロセスの孤児化防止（Issue #509）。
//!
//! `yt-browser` が異常終了（`panic = "abort"` やタスクマネージャからの強制終了）した際に
//! 管理対象の子プロセスおよびその子孫（`ytb-player`・`mpv`・`yt-dlp`・`deno` 等）が
//! OS 上へ残留しないよう、プロセス共有の Win32 Job Object に
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` を設定して登録する。
//!
//! 最重要不変条件:
//! - 親プロセス自身（`GetCurrentProcess()`）はこの Job Object へ登録しない。
//!   終了直前に起動する再起動プロセスや NSIS 更新インストーラ、およびネイティブホストなど
//!   親終了後も生存が必要なプロセスが Job 継承で強制終了されるのを防ぐためである。
//! - `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK` / `JOB_OBJECT_LIMIT_BREAKAWAY_OK` は付与しない。
//!   凍結バイナリ（PyInstaller 版 `yt-dlp.exe` 等）が起動する子孫プロセスが Job から
//!   逸脱して孤児化するのを防ぐためである。

use std::process::Stdio;
use tokio::process::{Child, Command};

/// プロセス共有の Win32 Job Object を事前初期化する。
///
/// 並列 `spawn()` の初回実行前に呼ぶことで、子プロセス生成から Job 登録までの
/// 初期化待ち窓を最小化する。非 Windows 環境では何もしない。
#[cfg(windows)]
pub fn ensure_initialized() {
    let _ = win_impl::child_job();
}

/// プロセス共有の Win32 Job Object を事前初期化する。
///
/// 非 Windows 環境では何もしない。
#[cfg(not(windows))]
pub fn ensure_initialized() {}

/// 管理対象の子プロセスをプロセス共有の Win32 Job Object へ登録する。
///
/// Job Object の初期化または登録に失敗しても子プロセス起動自体は失敗させず、
/// 既存の `kill_on_drop(true)` 経路で継続する。
/// 非 Windows 環境では何もしない。
#[cfg(windows)]
pub fn assign_child(child: &mut Child) {
    win_impl::assign_child(child);
}

/// 管理対象の子プロセスをプロセス共有の Win32 Job Object へ登録する。
///
/// 非 Windows 環境では何もしない。
#[cfg(not(windows))]
pub fn assign_child(child: &mut Child) {
    let _ = child;
}

/// `Command::output()` 相当の処理を Win32 Job Object 登録付きで実行する。
///
/// `stdin(Stdio::null())`・`stdout(Stdio::piped())`・`stderr(Stdio::piped())`・
/// `kill_on_drop(true)` を明示設定し、Job Object 事前初期化後に `spawn()` して
/// 直後に [`assign_child`] を呼び、`wait_with_output().await` で完了を待つ。
/// `tokio::time::timeout` 等でキャンセルされた場合は内部の `Child` がドロップされ
/// `kill_on_drop(true)` により即時終了し、親プロセス異常終了時は Win32 Job Object で回収される。
pub async fn output_in_job(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    ensure_initialized();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    assign_child(&mut child);
    child.wait_with_output().await
}

/// `stdout` のみ取得し `stderr` を破棄するコマンド実行を Win32 Job Object 登録付きで行う。
///
/// `stdin(Stdio::null())`・`stdout(Stdio::piped())`・`stderr(Stdio::null())`・
/// `kill_on_drop(true)` を明示設定し、Job Object 事前初期化後に `spawn()` して
/// 直後に [`assign_child`] を呼び、`wait_with_output().await` で完了を待つ。
/// `tokio::time::timeout` 等でキャンセルされた場合は内部の `Child` がドロップされ
/// `kill_on_drop(true)` により即時終了し、親プロセス異常終了時は Win32 Job Object で回収される。
pub async fn output_stdout_in_job(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    ensure_initialized();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    assign_child(&mut child);
    child.wait_with_output().await
}

#[cfg(windows)]
mod win_impl {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;
    use tokio::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// プロセス寿命の間だけ保持する Win32 Job Object ハンドル。
    ///
    /// プロセス終了時に OS がカーネルハンドルを閉じることで
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` が発火し、配下の子孫プロセスが一括回収されるため、
    /// 意図的に `Drop` を実装せず `static` でプロセス終了まで保持する。
    pub(super) struct JobHandle(pub(super) HANDLE);

    // SAFETY: Win32 の Job Object カーネルハンドルはプロセス共通のカーネルオブジェクトテーブル上の
    // 値であり、任意のスレッドから `AssignProcessToJobObject` に渡して安全に使用できる。
    // ハンドル自体はプロセス終了まで閉じられず、可変アクセスも存在しない。
    unsafe impl Send for JobHandle {}
    // SAFETY: 同上。複数スレッドから同時に `AssignProcessToJobObject` へ共有参照として渡しても
    // Win32 カーネル側で同期されるため安全。
    unsafe impl Sync for JobHandle {}

    static CHILD_JOB: OnceLock<Option<JobHandle>> = OnceLock::new();
    static ASSIGN_WARN_EMITTED: AtomicBool = AtomicBool::new(false);

    /// プロセス共有の Job Object を遅延初期化する。
    /// 生成・設定失敗時は `OnceLock` により初回のみ警告ログを出して `None` を返す。
    pub(super) fn child_job() -> Option<&'static JobHandle> {
        CHILD_JOB.get_or_init(init_child_job).as_ref()
    }

    fn init_child_job() -> Option<JobHandle> {
        // SAFETY: NULL セキュリティ属性（既定 DACL・非継承）および無名 Job での生成。
        // 戻り値が NULL または INVALID_HANDLE_VALUE の場合はエラーとして即座に戻る。
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            // SAFETY: 直前の Win32 API 呼び出しのエラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            tracing::warn!(
                win32_error = err,
                "子プロセス管理用 Win32 Job Object の生成に失敗しました（kill_on_drop のみで継続）"
            );
            return None;
        }

        // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` は純粋な C 構造体でありゼロ初期化が有効。
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `handle` は直前の `CreateJobObjectW` で取得した有効な Job Object ハンドルであり、
        // `info` は適切に初期化・アラインされた `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` の
        // 正確なバイト長を渡している。所有権移転は発生しない。
        let set_ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set_ok == 0 {
            // SAFETY: 直前の `SetInformationJobObject` 失敗のエラーコード取得のみで副作用はない。
            let err = unsafe { GetLastError() };
            // SAFETY: `handle` は直前の `CreateJobObjectW` で取得したローカル所有の有効な
            // Job Object ハンドルであり、失敗経路で 1 回だけ閉じて解放する。
            unsafe {
                CloseHandle(handle);
            }
            tracing::warn!(
                win32_error = err,
                "Win32 Job Object への KILL_ON_JOB_CLOSE 設定に失敗しました（kill_on_drop のみで継続）"
            );
            return None;
        }

        Some(JobHandle(handle))
    }

    /// `AssignProcessToJobObject` 失敗時の既終了判定とログ抑制分岐。
    /// 既終了短命子プロセスであれば `false`（実失敗でない）、生存中実失敗であれば `true` を返す。
    pub(super) fn handle_assign_failure(child: &mut Child, win32_error: u32) -> bool {
        if child.try_wait().ok().flatten().is_some() {
            tracing::debug!(
                win32_error,
                "短命子プロセスは Win32 Job Object 登録前に終了済みでした"
            );
            return false;
        }

        if !ASSIGN_WARN_EMITTED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                win32_error,
                "子プロセスの Win32 Job Object 登録に失敗しました（以降の同種エラーは debug で記録し kill_on_drop で継続）"
            );
        } else {
            tracing::debug!(
                win32_error,
                "子プロセスの Win32 Job Object 登録に失敗しました"
            );
        }
        true
    }

    pub(super) fn assign_child(child: &mut Child) {
        let Some(job) = child_job() else {
            return;
        };
        let Some(raw_handle) = child.raw_handle() else {
            return;
        };

        // SAFETY: `job.0` はプロセス終了まで有効な Job Object ハンドルであり、
        // `raw_handle` は `&mut Child` の借用中に有効な子プロセスハンドル（所有権は `Child` が保持したまま
        // 非所有で渡す）。親プロセス自身ではなく管理対象の子プロセスハンドルのみを渡す。
        let assigned = unsafe { AssignProcessToJobObject(job.0, raw_handle) };
        if assigned != 0 {
            return;
        }

        // SAFETY: 直前の `AssignProcessToJobObject` 失敗のエラーコードを取得する。
        // 後続の `child.try_wait()` がスレッドの LastError を上書きする前に読む。
        let err = unsafe { GetLastError() };
        let _ = handle_assign_failure(child, err);
    }

    #[cfg(test)]
    pub(super) fn warn_emitted_flag() -> bool {
        ASSIGN_WARN_EMITTED.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JOB-01: プロセス共有 Job Object が初期化され同一ハンドルを返すこと、
    /// および親プロセス自身は Job Object に登録されていないこと。
    #[cfg(windows)]
    #[test]
    fn job_01_shared_job_initialized_and_parent_not_assigned() {
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let first = win_impl::child_job().expect("Job Object が初期化されること");
        let second = win_impl::child_job().expect("2 回目も同一 Job Object が返ること");
        assert_eq!(first.0, second.0);
        assert!(!first.0.is_null());

        let mut in_job: i32 = -1;
        // SAFETY: `GetCurrentProcess()` は自プロセスの擬似ハンドル、`first.0` は有効な Job ハンドル、
        // `&mut in_job` は有効な書き込み先。
        let ok = unsafe { IsProcessInJob(GetCurrentProcess(), first.0, &mut in_job) };
        assert_ne!(ok, 0, "IsProcessInJob が成功すること");
        assert_eq!(
            in_job, 0,
            "最重要不変条件: 親プロセス自身は CHILD_JOB へ登録されていてはならない"
        );
    }

    /// JOB-02: `output_in_job` が stdout/stderr を取得でき、存在しないバイナリで
    /// `io::ErrorKind::NotFound` を維持すること。
    #[tokio::test]
    async fn job_02_output_in_job_captures_output_and_preserves_not_found() {
        let mut ok_cmd = echo_stdout_and_stderr_command("hello-stdout", "hello-stderr");
        let out = output_in_job(&mut ok_cmd)
            .await
            .expect("echo コマンドが成功すること");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains("hello-stdout"),
            "stdout に期待文字列が含まれること: {stdout:?}"
        );
        assert!(
            stderr.contains("hello-stderr"),
            "stderr に期待文字列が含まれること: {stderr:?}"
        );

        let mut missing = Command::new("__ytb_nonexistent_binary_for_job_02__");
        let err = output_in_job(&mut missing)
            .await
            .expect_err("存在しないバイナリは Err になること");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// JOB-03: `output_stdout_in_job` が stdout を取得しつつ stderr を破棄すること。
    #[tokio::test]
    async fn job_03_output_stdout_in_job_discards_stderr() {
        let mut cmd = echo_stdout_and_stderr_command("only-stdout", "dropped-stderr");
        let out = output_stdout_in_job(&mut cmd)
            .await
            .expect("echo コマンドが成功すること");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("only-stdout"),
            "stdout に期待文字列が含まれること: {stdout:?}"
        );
        assert!(
            out.stderr.is_empty(),
            "stderr は Stdio::null により空であること: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// JOB-04: OS 上で終了済みかつ Tokio 未回収（`raw_handle().is_some()`）の子プロセスに対し、
    /// `assign_child` と既終了失敗ハンドラが安全に動作し警告抑制フラグを誤点灯させないこと、
    /// および回収済み（`raw_handle().is_none()`）の 2 回目呼び出しも安全に早期リターンすること。
    #[cfg(windows)]
    #[tokio::test]
    async fn job_04_assign_child_after_exit_is_safe_and_does_not_trip_warn_flag() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // 1. OS 上で終了済みだが Tokio 未回収（raw_handle == Some）の Child に対して assign_child を呼ぶ。
        let mut cmd = echo_stdout_and_stderr_command("quick", "exit");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("短命子プロセスの起動に成功すること");
        let raw_handle = child
            .raw_handle()
            .expect("wait 前のため raw_handle が存在すること");
        // SAFETY: `raw_handle` は未 wait の `child` が所有する有効なプロセスハンドル。
        let waited = unsafe { WaitForSingleObject(raw_handle, 5_000) };
        assert_eq!(
            waited, WAIT_OBJECT_0,
            "短命子プロセスが 5 秒以内に OS 上で終了すること"
        );
        assert!(
            child.raw_handle().is_some(),
            "Tokio 未回収のまま assign_child へ渡せる状態であること"
        );

        assign_child(&mut child);

        // Windows バージョンによっては終了直後のハンドルに対して AssignProcessToJobObject が
        // 成功する場合と失敗（try_wait で回収）する場合がある。いずれでも警告フラグは立たず、
        // 失敗経路自体も handle_assign_failure で既終了判定・回収されることを確定検証する。
        if child.raw_handle().is_some() {
            // AssignProcessToJobObject が成功した場合でも、失敗ハンドラの既終了分岐を直接検証する。
            let is_live_failure = win_impl::handle_assign_failure(&mut child, 5);
            assert!(
                !is_live_failure,
                "終了済み子プロセスは生存中実失敗と判定されてはならない"
            );
        }
        assert!(
            child.raw_handle().is_none(),
            "try_wait() により Child が回収済み（Done）になっていること"
        );
        assert!(
            !win_impl::warn_emitted_flag(),
            "終了済み子プロセスで生存中実失敗フラグが立ってはならない"
        );

        // 2. 回収済み（raw_handle == None）での 2 回目呼び出しも安全に早期リターンすること。
        assign_child(&mut child);
        assert!(
            !win_impl::warn_emitted_flag(),
            "回収済み Child の再呼び出しでも警告フラグが立ってはならない"
        );
    }

    #[cfg(windows)]
    fn echo_stdout_and_stderr_command(stdout_text: &str, stderr_text: &str) -> Command {
        let mut cmd = Command::new("cmd");
        cmd.args([
            "/C",
            &format!("echo {stdout_text} & echo {stderr_text} 1>&2"),
        ]);
        cmd.creation_flags(crate::util::CREATE_NO_WINDOW);
        cmd
    }

    #[cfg(not(windows))]
    fn echo_stdout_and_stderr_command(stdout_text: &str, stderr_text: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("printf '%s\\n' '{stdout_text}'; printf '%s\\n' '{stderr_text}' >&2"),
        ]);
        cmd
    }
}
