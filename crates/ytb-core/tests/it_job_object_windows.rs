//! Windows 統合テスト: Win32 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）による
//! 親プロセス強制終了時の管理対象子・孫プロセス自動消滅と、非管理対象プロセスの生存維持を検証する。
//!
//! テスト ID:
//! - `JOB-05`: ヘルパ親を `TerminateProcess` で強制終了した際、
//!   - `assign_child` で登録した管理対象子プロセスが 5 秒以内に自動消滅すること
//!   - 管理対象子プロセスから Job 継承で起動された孫プロセスも 5 秒以内に自動消滅すること
//!   - `assign_child` を呼ばずに起動した非管理対象子プロセス（再起動・NSIS インストーラ相当）は
//!     親強制終了後も生存し続けること（親プロセス自身が Job に入っていないことの実証）
//! - `JOB-06`: 呼び出し側が `kill_on_drop` を設定していない `Command` を
//!   `output_in_job` / `output_stdout_in_job` 経由で実行し、Future をキャンセル（ドロップ）した際、
//!   親プロセス生存中（Job 未クローズ）であっても子プロセスが即座に終了回収されること

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE,
};
use ytb_core::util::CREATE_NO_WINDOW;

const HELPER_ROLE_ENV: &str = "YTB_TEST_JOB_OBJECT_ROLE";
const HELPER_PID_FILE_ENV: &str = "YTB_TEST_JOB_OBJECT_PID_FILE";
const TEST_FN_NAME: &str = "job_05_terminate_parent_kills_managed_tree_and_preserves_unmanaged";
const TEST_FN_NAME_JOB_06: &str =
    "job_06_output_helpers_kill_child_on_cancel_without_caller_kill_on_drop";
const PARENT_FORCED_EXIT_CODE: u32 = 99;
const WAIT_KILL_TIMEOUT_MS: u32 = 5_000;
const UNMANAGED_SURVIVE_CHECK_MS: u32 = 200;
const HELPER_MAX_LIFETIME: Duration = Duration::from_secs(60);

/// テスト終了時（パニック時を含む）に未終了のヘルパプロセスを確実に後始末する RAII ガード。
struct ProcessHandleGuard {
    handle: HANDLE,
    pid: u32,
}

impl ProcessHandleGuard {
    fn open(pid: u32) -> Self {
        // SAFETY: 対象 PID に対し待機および後始末用終了権限のみでプロセスハンドルを開く。
        // 取得失敗時は NULL を返却するため直後に検査する。
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        assert!(
            !handle.is_null(),
            "PID {pid} の OpenProcess に失敗しました (win32_error={})",
            // SAFETY: 直前の Win32 API 失敗時のエラーコード取得のみ。
            unsafe { GetLastError() }
        );
        Self { handle, pid }
    }

    fn wait(&self, timeout_ms: u32) -> u32 {
        // SAFETY: `self.handle` は `PROCESS_SYNCHRONIZE` 権限付きの有効なプロセスハンドル。
        unsafe { WaitForSingleObject(self.handle, timeout_ms) }
    }
}

impl Drop for ProcessHandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` は `Drop` 完了まで有効であり、未終了時のみ強制終了して
        // 終了待機したうえで 1 回だけ `CloseHandle` する。
        unsafe {
            if WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT {
                let _ = TerminateProcess(self.handle, 1);
                let _ = WaitForSingleObject(self.handle, WAIT_KILL_TIMEOUT_MS);
            }
            CloseHandle(self.handle);
        }
    }
}

fn spawn_self_helper_std(role: &str) -> StdCommand {
    let exe = std::env::current_exe().expect("テスト実行ファイルパスの取得に成功すること");
    let mut cmd = StdCommand::new(exe);
    cmd.args(["--exact", TEST_FN_NAME, "--nocapture"])
        .env(HELPER_ROLE_ENV, role)
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn spawn_self_helper_tokio_for(test_fn_name: &str, role: &str) -> tokio::process::Command {
    let exe = std::env::current_exe().expect("テスト実行ファイルパスの取得に成功すること");
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["--exact", test_fn_name, "--nocapture"])
        .env(HELPER_ROLE_ENV, role)
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn spawn_self_helper_tokio(role: &str) -> tokio::process::Command {
    spawn_self_helper_tokio_for(TEST_FN_NAME, role)
}

fn read_prefixed_line<R: BufRead>(reader: &mut R, prefix: &str) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .expect("ヘルパ stdout からの読み取りに成功すること");
        assert!(
            n > 0,
            "'{prefix}' 行を受信する前にヘルパ stdout が EOF になりました"
        );
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
}

fn sleep_until_killed() -> ! {
    let start = Instant::now();
    while start.elapsed() < HELPER_MAX_LIFETIME {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(0);
}

fn run_helper_grandchild() -> ! {
    sleep_until_killed();
}

fn run_helper_unmanaged_child() -> ! {
    sleep_until_killed();
}

fn run_helper_managed_child() -> ! {
    // 親が `assign_child` を完了してから合図を送るため、まず "SPAWN" を待つ。
    // これにより Job 登録と孫プロセス起動の競合を完全に排除する。
    let stdin = std::io::stdin();
    let mut line = String::new();
    let n = stdin
        .lock()
        .read_line(&mut line)
        .expect("managed_child の stdin 読み取りに成功すること");
    if n == 0 || line.trim() != "SPAWN" {
        std::process::exit(2);
    }

    let mut grandchild = spawn_self_helper_std("grandchild")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("grandchild 起動に成功すること");

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "GRANDCHILD {}", grandchild.id())
        .expect("GRANDCHILD 通知の書き出しに成功すること");
    stdout.flush().expect("stdout フラッシュに成功すること");
    drop(stdout);

    // 親強制終了時は Job Object により grandchild と同時に終了する。
    // 万一の異常時も grandchild 側の上限タイマーで自然終了し wait が返る。
    let _ = grandchild.wait();
    std::process::exit(0);
}

fn run_helper_parent() -> ! {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .expect("tokio ランタイム初期化に成功すること");

    let (managed_pid, grandchild_pid, unmanaged_pid, _managed_child, _unmanaged_child) = rt
        .block_on(async {
            let mut managed_cmd = spawn_self_helper_tokio("managed_child");
            managed_cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut managed_child = managed_cmd
                .spawn()
                .expect("managed_child 起動に成功すること");
            let managed_pid = managed_child
                .id()
                .expect("managed_child の PID が取得できること");

            // 管理対象子プロセスを Win32 Job Object へ登録する。
            ytb_core::util::job_object::assign_child(&mut managed_child);

            // Job 登録完了後に managed_child へ孫プロセス起動を許可する。
            {
                use tokio::io::AsyncWriteExt;
                let mut managed_stdin = managed_child
                    .stdin
                    .take()
                    .expect("managed_child の stdin が取得できること");
                managed_stdin
                    .write_all(b"SPAWN\n")
                    .await
                    .expect("SPAWN 送信に成功すること");
                managed_stdin
                    .flush()
                    .await
                    .expect("SPAWN フラッシュに成功すること");
            }

            let grandchild_pid: u32 = {
                use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader};
                let managed_stdout = managed_child
                    .stdout
                    .take()
                    .expect("managed_child の stdout が取得できること");
                let mut reader = TokioBufReader::new(managed_stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader
                        .read_line(&mut line)
                        .await
                        .expect("managed_child stdout 読み取りに成功すること");
                    assert!(n > 0, "GRANDCHILD 行を受信する前に EOF になりました");
                    if let Some(rest) = line.trim().strip_prefix("GRANDCHILD ") {
                        break rest
                            .parse::<u32>()
                            .expect("grandchild PID が u32 として解釈できること");
                    }
                }
            };

            // 非管理対象子プロセス（再起動・NSIS 更新インストーラ相当）は `assign_child` を呼ばない。
            let mut unmanaged_cmd = spawn_self_helper_tokio("unmanaged_child");
            unmanaged_cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let unmanaged_child = unmanaged_cmd
                .spawn()
                .expect("unmanaged_child 起動に成功すること");
            let unmanaged_pid = unmanaged_child
                .id()
                .expect("unmanaged_child の PID が取得できること");

            (
                managed_pid,
                grandchild_pid,
                unmanaged_pid,
                managed_child,
                unmanaged_child,
            )
        });

    {
        let mut stdout = std::io::stdout().lock();
        writeln!(
            stdout,
            "READY {managed_pid} {grandchild_pid} {unmanaged_pid}"
        )
        .expect("READY 通知の書き出しに成功すること");
        stdout.flush().expect("READY フラッシュに成功すること");
    }

    // テスト本体が事前 OpenProcess を完了して "GO" を送るまで待機する。
    let stdin = std::io::stdin();
    let mut line = String::new();
    let n = stdin
        .lock()
        .read_line(&mut line)
        .expect("parent の stdin 読み取りに成功すること");
    if n == 0 || line.trim() != "GO" {
        std::process::exit(3);
    }

    // Rust の Drop / kill_on_drop を一切走らせずにプロセス自身を即座に強制終了する。
    // SAFETY: `GetCurrentProcess()` は自プロセスの擬似ハンドルであり、異常終了を再現するため
    // 固定終了コードで即時終了させる。
    unsafe {
        TerminateProcess(GetCurrentProcess(), PARENT_FORCED_EXIT_CODE);
    }
    unreachable!("TerminateProcess(GetCurrentProcess(), ...) は戻らない");
}

#[test]
fn job_05_terminate_parent_kills_managed_tree_and_preserves_unmanaged() {
    if let Ok(role) = std::env::var(HELPER_ROLE_ENV) {
        match role.as_str() {
            "parent" => run_helper_parent(),
            "managed_child" => run_helper_managed_child(),
            "grandchild" => run_helper_grandchild(),
            "unmanaged_child" => run_helper_unmanaged_child(),
            other => panic!("未知のヘルパ役割: {other}"),
        }
    }

    let mut parent = spawn_self_helper_std("parent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ヘルパ親プロセスの起動に成功すること");

    let mut parent_stdin = parent
        .stdin
        .take()
        .expect("ヘルパ親の stdin が取得できること");
    let parent_stdout = parent
        .stdout
        .take()
        .expect("ヘルパ親の stdout が取得できること");
    let mut reader = BufReader::new(parent_stdout);

    let ready_payload = read_prefixed_line(&mut reader, "READY ");
    let pids: Vec<u32> = ready_payload
        .split_whitespace()
        .map(|s| s.parse::<u32>().expect("PID が u32 として解釈できること"))
        .collect();
    assert_eq!(
        pids.len(),
        3,
        "READY 行は 3 つの PID を含むこと: {ready_payload:?}"
    );
    let (managed_pid, grandchild_pid, unmanaged_pid) = (pids[0], pids[1], pids[2]);

    // 親プロセス終了前に全対象プロセスのハンドルを取得し、PID 再利用や早期消滅レースを防ぐ。
    let managed_guard = ProcessHandleGuard::open(managed_pid);
    let grandchild_guard = ProcessHandleGuard::open(grandchild_pid);
    let unmanaged_guard = ProcessHandleGuard::open(unmanaged_pid);

    assert_eq!(
        managed_guard.wait(0),
        WAIT_TIMEOUT,
        "親終了前は managed_child (PID={}) が生存していること",
        managed_guard.pid
    );
    assert_eq!(
        grandchild_guard.wait(0),
        WAIT_TIMEOUT,
        "親終了前は grandchild (PID={}) が生存していること",
        grandchild_guard.pid
    );
    assert_eq!(
        unmanaged_guard.wait(0),
        WAIT_TIMEOUT,
        "親終了前は unmanaged_child (PID={}) が生存していること",
        unmanaged_guard.pid
    );

    // ヘルパ親へ強制終了を指示する。
    writeln!(parent_stdin, "GO").expect("GO 送信に成功すること");
    parent_stdin.flush().expect("GO フラッシュに成功すること");
    drop(parent_stdin);

    let status = parent.wait().expect("ヘルパ親の終了待機に成功すること");
    assert_eq!(
        status.code(),
        Some(PARENT_FORCED_EXIT_CODE as i32),
        "ヘルパ親が TerminateProcess の終了コード {PARENT_FORCED_EXIT_CODE} で強制終了すること"
    );

    // 管理対象の子・孫は Job Object（KILL_ON_JOB_CLOSE）により自動消滅すること。
    assert_eq!(
        managed_guard.wait(WAIT_KILL_TIMEOUT_MS),
        WAIT_OBJECT_0,
        "親強制終了後、管理対象 managed_child (PID={}) が {WAIT_KILL_TIMEOUT_MS}ms 以内に消滅すること",
        managed_guard.pid
    );
    assert_eq!(
        grandchild_guard.wait(WAIT_KILL_TIMEOUT_MS),
        WAIT_OBJECT_0,
        "親強制終了後、Job 継承した grandchild (PID={}) が {WAIT_KILL_TIMEOUT_MS}ms 以内に消滅すること",
        grandchild_guard.pid
    );

    // 非管理対象の子プロセスは親プロセス自身が Job に入っていないため生存継続すること。
    assert_eq!(
        unmanaged_guard.wait(UNMANAGED_SURVIVE_CHECK_MS),
        WAIT_TIMEOUT,
        "親強制終了後も非管理対象 unmanaged_child (PID={}) は生存していること（親自身は Job 未登録）",
        unmanaged_guard.pid
    );

    // `unmanaged_guard` 等の Drop で残存プロセスを確実に TerminateProcess + CloseHandle する。
}

fn run_helper_pid_file_sleeper() -> ! {
    let pid_file = PathBuf::from(
        std::env::var_os(HELPER_PID_FILE_ENV)
            .expect("PID ファイルパス環境変数が設定されていること"),
    );
    let tmp_file = pid_file.with_extension("pid.tmp");
    std::fs::write(&tmp_file, std::process::id().to_string())
        .expect("一時 PID ファイル書き込みに成功すること");
    std::fs::rename(&tmp_file, &pid_file).expect("PID ファイルの原子的配置に成功すること");
    sleep_until_killed();
}

async fn assert_output_helper_kills_on_cancel(use_stdout_only: bool) {
    let dir = tempfile::tempdir().expect("一時ディレクトリ作成に成功すること");
    let pid_file = dir.path().join("child.pid");

    // 呼び出し側で `kill_on_drop(true)` を一切設定しない Command を渡す。
    let mut cmd = spawn_self_helper_tokio_for(TEST_FN_NAME_JOB_06, "pid_file_sleeper");
    cmd.env(HELPER_PID_FILE_ENV, &pid_file);

    let guard = {
        let fut = async {
            if use_stdout_only {
                ytb_core::util::job_object::output_stdout_in_job(&mut cmd).await
            } else {
                ytb_core::util::job_object::output_in_job(&mut cmd).await
            }
        };
        tokio::pin!(fut);

        let deadline = Instant::now() + Duration::from_millis(WAIT_KILL_TIMEOUT_MS as u64);
        let pid = loop {
            tokio::select! {
                res = &mut fut => {
                    panic!("待機中ヘルパがキャンセル前に予期せず終了しました: {res:?}");
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    if let Ok(content) = std::fs::read_to_string(&pid_file) {
                        if let Ok(pid) = content.trim().parse::<u32>() {
                            break pid;
                        }
                    }
                    assert!(
                        Instant::now() < deadline,
                        "子プロセスが PID ファイルを {WAIT_KILL_TIMEOUT_MS}ms 以内に書き出すこと"
                    );
                }
            }
        };

        let guard = ProcessHandleGuard::open(pid);
        assert_eq!(
            guard.wait(0),
            WAIT_TIMEOUT,
            "キャンセル前は子プロセス (PID={}) が生存していること",
            guard.pid
        );
        // ブロック終了で `fut` がドロップ（キャンセル）される。
        guard
    };

    // 親プロセスは生存中（Job 未クローズ）だが、ヘルパ内部の `kill_on_drop(true)` により
    // 子プロセスが即座に終了回収されること。
    assert_eq!(
        guard.wait(WAIT_KILL_TIMEOUT_MS),
        WAIT_OBJECT_0,
        "output ヘルパ（stdout_only={use_stdout_only}）のキャンセル時に子プロセス (PID={}) が {WAIT_KILL_TIMEOUT_MS}ms 以内に終了すること",
        guard.pid
    );
}

#[tokio::test]
async fn job_06_output_helpers_kill_child_on_cancel_without_caller_kill_on_drop() {
    if let Ok(role) = std::env::var(HELPER_ROLE_ENV) {
        if role == "pid_file_sleeper" {
            run_helper_pid_file_sleeper();
        }
        panic!("JOB-06 で未知のヘルパ役割: {role}");
    }

    assert_output_helper_kills_on_cancel(false).await;
    assert_output_helper_kills_on_cancel(true).await;
}
