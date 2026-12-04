mod monitor;
mod normalize;
mod protocol;
pub(crate) mod selection;

use protocol::{OcrProbeResponse, OcrWorkerRequest, OcrWorkerResponse};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver},
        Arc, Mutex,
    },
    time::Duration,
};

pub use monitor::start_automatic_detection;
pub use normalize::{is_safe_name_match_for_overlay, match_augment_name};
pub use protocol::{OcrProbeResult, OcrScreenResult};

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    responses: Receiver<std::io::Result<String>>,
}

pub struct OcrClient {
    packaged_executable: Option<PathBuf>,
    packaged_layout: Option<PathBuf>,
    development_dir: PathBuf,
    process: Option<WorkerProcess>,
    lifecycle: Arc<WorkerLifecycle>,
}

struct WorkerLifecycle {
    exiting: AtomicBool,
    worker_pid: AtomicU32,
    // Guards only the brief spawn + Job-object assignment + PID registration window,
    // never held across blocking OCR I/O waits.
    spawn_guard: Mutex<()>,
    #[cfg(windows)]
    job: Option<WorkerJob>,
}

impl WorkerLifecycle {
    fn new() -> Self {
        Self {
            exiting: AtomicBool::new(false),
            worker_pid: AtomicU32::new(0),
            spawn_guard: Mutex::new(()),
            #[cfg(windows)]
            job: WorkerJob::new(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct OcrExitControl {
    lifecycle: Arc<WorkerLifecycle>,
}

impl OcrExitControl {
    pub(crate) fn terminate_now(&self) {
        self.lifecycle.exiting.store(true, Ordering::SeqCst);
        let _guard = self
            .lifecycle
            .spawn_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(windows)]
        if let Some(job) = &self.lifecycle.job {
            job.terminate();
        }
        let pid = self.lifecycle.worker_pid.swap(0, Ordering::SeqCst);
        if pid != 0 {
            terminate_process_by_pid(pid);
        }
    }
}

#[cfg(windows)]
struct WorkerJob(usize);

#[cfg(windows)]
impl WorkerJob {
    fn new() -> Option<Self> {
        use std::ffi::c_void;
        use std::mem::size_of;
        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                info_class: u32,
                info: *const c_void,
                length: u32,
            ) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if job.is_null() {
            return None;
        }
        let info = JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation {
                per_process_user_time_limit: 0,
                per_job_user_time_limit: 0,
                limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                minimum_working_set_size: 0,
                maximum_working_set_size: 0,
                active_process_limit: 0,
                affinity: 0,
                priority_class: 0,
                scheduling_class: 0,
            },
            io_info: IoCounters {
                read_operation_count: 0,
                write_operation_count: 0,
                other_operation_count: 0,
                read_transfer_count: 0,
                write_transfer_count: 0,
                other_transfer_count: 0,
            },
            process_memory_limit: 0,
            job_memory_limit: 0,
            peak_process_memory_used: 0,
            peak_job_memory_used: 0,
        };
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            unsafe { CloseHandle(job) };
            return None;
        }
        Some(Self(job as usize))
    }

    fn assign(&self, child: &Child) {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        }
        let _ = unsafe { AssignProcessToJobObject(self.0 as *mut c_void, child.as_raw_handle()) };
    }

    fn terminate(&self) {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        }
        let _ = unsafe { TerminateJobObject(self.0 as *mut c_void, 1) };
    }
}

#[cfg(windows)]
impl Drop for WorkerJob {
    fn drop(&mut self) {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if self.0 != 0 {
            unsafe { CloseHandle(self.0 as *mut c_void) };
        }
    }
}

#[cfg(windows)]
fn terminate_process_by_pid(pid: u32) {
    use std::ffi::c_void;
    const PROCESS_TERMINATE: u32 = 0x0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if !handle.is_null() {
        unsafe {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
fn terminate_process_by_pid(_pid: u32) {}

impl OcrClient {
    pub fn warmup(&mut self) -> Result<(), String> {
        let request = serde_json::to_string(&OcrWorkerRequest { action: "warmup".to_string(), language: "ch".to_string() })
            .map_err(|error| format!("准备 OCR 请求失败：{error}"))?;
        let response: serde_json::Value = self.exchange_request(&request, Duration::from_secs(30))?;
        if let Some(error) = response.get("error").and_then(serde_json::Value::as_str) { return Err(error.to_string()); }
        if response.get("ready").and_then(serde_json::Value::as_bool) != Some(true) { return Err("OCR 初始化没有完成".to_string()); }
        Ok(())
    }
    pub fn new(
        packaged_executable: Option<PathBuf>,
        packaged_layout: Option<PathBuf>,
        development_dir: PathBuf,
    ) -> Self {
        Self {
            packaged_executable,
            packaged_layout,
            development_dir,
            process: None,
            lifecycle: Arc::new(WorkerLifecycle::new()),
        }
    }

    pub(crate) fn exit_control(&self) -> OcrExitControl {
        OcrExitControl {
            lifecycle: Arc::clone(&self.lifecycle),
        }
    }

    pub fn recognize_current_screen(&mut self, only_if_augment_choice: bool) -> Result<OcrScreenResult, String> {
        let request = serde_json::to_string(&OcrWorkerRequest {
            action: if only_if_augment_choice { "recognize_augment_choice" } else { "recognize_current_screen" }.to_string(),
            language: "ch".to_string(),
        })
        .map_err(|error| format!("准备 OCR 请求失败：{error}"))?;

        let response: OcrWorkerResponse = self.exchange_request(&request, Duration::from_secs(15))?;
        if let Some(error) = response.error {
            return Err(error);
        }
        Ok(OcrScreenResult {
            game_window_handle: response.game_window_handle,
            augment_choice: response.augment_choice,
            screen_width: response.screen_width,
            screen_height: response.screen_height,
            monitor: response.monitor,
            game_window: response.game_window,
            cards: response.cards,
        })
    }

    pub fn probe_current_screen(&mut self) -> Result<OcrProbeResult, String> {
        let request = serde_json::to_string(&OcrWorkerRequest {
            action: "probe_augment_screen".to_string(),
            language: "ch".to_string(),
        })
        .map_err(|error| format!("准备画面探测请求失败：{error}"))?;
        let response: OcrProbeResponse = self.exchange_request(&request, Duration::from_secs(5))?;
        if let Some(error) = response.error {
            return Err(error);
        }
        Ok(OcrProbeResult {
            hud_selected_name: response.hud_selected_name,
            shop_visible: response.shop_visible,
            game_foreground: response.game_foreground,
            augment_choice: response.augment_choice,
            card_metrics: response.card_metrics,
            game_window: response.game_window,
        })
    }

    fn exchange_request<T: serde::de::DeserializeOwned>(
        &mut self, request: &str, timeout: Duration,
    ) -> Result<T, String> {
        self.ensure_worker()?;
        let result = (|| {
            let process = self.process.as_mut().expect("worker was started");
            writeln!(process.stdin, "{request}").and_then(|_| process.stdin.flush())
                .map_err(|error| format!("发送 OCR 请求失败：{error}"))?;
            let line = process.responses.recv_timeout(timeout)
                .map_err(|error| format!("等待 OCR 响应失败：{error}"))?
                .map_err(|error| format!("读取 OCR 结果失败：{error}"))?;
            if line.trim().is_empty() {
                return Err("OCR 进程返回了空响应".to_string());
            }
            serde_json::from_str(&line).map_err(|error| format!("解析 OCR 结果失败：{error}"))
        })();
        if result.is_err() { self.reset_worker(); }
        result
    }

    fn ensure_worker(&mut self) -> Result<(), String> {
        if self.lifecycle.exiting.load(Ordering::SeqCst) {
            return Err("应用正在退出".to_string());
        }
        let worker_is_running = self
            .process
            .as_mut()
            .is_some_and(|process| matches!(process.child.try_wait(), Ok(None)));
        if worker_is_running {
            return Ok(());
        }
        self.reset_worker();

        if let Some(executable) = self
            .packaged_executable
            .as_ref()
            .filter(|path| !cfg!(debug_assertions) && path.is_file())
        {
            let layout = self
                .packaged_layout
                .as_ref()
                .filter(|path| path.is_file())
                .ok_or_else(|| "安装包缺少 OCR 裁切配置。".to_string())?;
            let mut command = Command::new(executable);
            command.arg("--layout").arg(layout);
            command.current_dir(executable.parent().unwrap_or(Path::new(".")));
            return self.spawn_and_install(command);
        }

        let script = self.development_dir.join("worker.py");
        let layout = self.development_dir.join("card-layout.json");
        if !script.is_file() || !layout.is_file() {
            return Err(
                "找不到 OCR 识别组件。请重新安装应用，或在开发环境运行 workers/ocr/build.ps1。"
                    .to_string(),
            );
        }

        let project_python = self
            .development_dir
            .join(".venv")
            .join("Scripts")
            .join("python.exe");
        let mut python = if project_python.is_file() {
            Command::new(project_python)
        } else {
            Command::new("python")
        };
        python.arg(&script).arg("--layout").arg(&layout);
        match self.spawn_and_install(python) {
            Ok(()) => Ok(()),
            Err(first_error) => {
                if self.lifecycle.exiting.load(Ordering::SeqCst) {
                    return Err(first_error);
                }
                let mut py_launcher = Command::new("py");
                py_launcher
                    .arg("-3")
                    .arg(&script)
                    .arg("--layout")
                    .arg(&layout);
                self.spawn_and_install(py_launcher).map_err(|_| {
                    format!(
                        "无法启动本地 OCR。请安装 Python 3.12 与 workers/ocr/requirements.txt 依赖。{first_error}"
                    )
                })
            }
        }
    }

    fn spawn_and_install(&mut self, command: Command) -> Result<(), String> {
        let _guard = self
            .lifecycle
            .spawn_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.lifecycle.exiting.load(Ordering::SeqCst) {
            return Err("应用正在退出".to_string());
        }
        let process = spawn_worker(command)?;
        #[cfg(windows)]
        if let Some(job) = &self.lifecycle.job {
            job.assign(&process.child);
        }
        self.lifecycle
            .worker_pid
            .store(process.child.id(), Ordering::SeqCst);
        self.process = Some(process);
        Ok(())
    }

    fn reset_worker(&mut self) {
        self.lifecycle.worker_pid.store(0, Ordering::SeqCst);
        if let Some(mut process) = self.process.take() {
            let _ = process.child.kill();
            let _ = process.child.wait();
        }
    }

    pub(crate) fn shutdown_for_exit(&mut self) {
        self.lifecycle.exiting.store(true, Ordering::SeqCst);
        self.shutdown();
    }

    pub fn shutdown(&mut self) {
        self.reset_worker();
    }
}

impl Drop for OcrClient {
    fn drop(&mut self) {
        self.reset_worker();
    }
}

fn spawn_worker(mut command: Command) -> Result<WorkerProcess, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if cfg!(debug_assertions) { Stdio::inherit() } else { Stdio::null() });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("启动 OCR 子进程失败：{error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "无法连接 OCR 子进程输入。".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法连接 OCR 子进程输出。".to_string())?;
    let (sender, responses) = mpsc::channel();
    if let Err(error) = std::thread::Builder::new().name("aram-ocr-stdout".into()).spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let failed = line.is_err();
            if sender.send(line).is_err() || failed { break; }
        }
    }) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("启动 OCR 输出读取线程失败：{error}"));
    }
    Ok(WorkerProcess { child, stdin, responses })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Echo each request as the response so these tests need no OCR installation.
    fn echo_worker() -> OcrClient {
        #[cfg(windows)]
        let command = {
            let mut cmd = Command::new("powershell.exe");
            cmd.args(["-NoProfile", "-NonInteractive", "-Command",
                "while ($null -ne ($line = [Console]::ReadLine())) { [Console]::WriteLine($line) }"]);
            cmd
        };
        #[cfg(not(windows))]
        let command = Command::new("cat");
        let mut client = OcrClient::new(None, None, PathBuf::new());
        client.process = Some(spawn_worker(command).unwrap());
        client
    }

    #[test]
    fn invalid_responses_discard_the_worker() {
        for invalid in ["invalid json", "", "true"] {
            let mut client = echo_worker();
            let timeout = Duration::from_secs(5);
            assert_eq!(client.exchange_request::<u32>("42", timeout).unwrap(), 42);
            assert!(client.exchange_request::<u32>(invalid, timeout).is_err());
            assert!(client.process.is_none());
        }
    }

    #[test]
    fn timeout_discards_the_pending_response_and_worker() {
        let mut client = echo_worker();
        let (_sender, never_responds) = mpsc::channel();
        client.process.as_mut().unwrap().responses = never_responds;
        assert!(client.exchange_request::<u32>("42", Duration::from_millis(20)).is_err());
        assert!(client.process.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn exit_control_terminates_blocked_worker_without_waiting_for_lock() {
        use std::sync::Mutex;
        use std::time::Instant;

        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"]);
        let mut client = OcrClient::new(None, None, PathBuf::new());
        client.spawn_and_install(command).unwrap();
        let exit_control = client.exit_control();
        let shared = Arc::new(Mutex::new(client));
        let worker_ref = Arc::clone(&shared);

        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let mut ocr = worker_ref.lock().unwrap();
            ocr.exchange_request::<u32>("42", Duration::from_secs(15))
        });

        std::thread::sleep(Duration::from_millis(120));
        exit_control.terminate_now();
        let result = handle.join().unwrap();
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(shared.lock().unwrap().ensure_worker().is_err());
    }
}
