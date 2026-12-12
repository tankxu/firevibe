//! 「刚才在哪个 app」—— 听写打字前得知道字该落到谁身上。
//!
//! 打字用的是 CGEvent，谁在前台就打给谁。所以按下麦克风时先记住前台 app，
//! 松手识别完如果前台变了（比如用户顺手点了 FireVibe 的窗口），
//! 先把它切回去再打，不然字就丢进一个没有输入框的窗口里，
//! 表现正好是「识别出来了但没填进去」。

#[cfg(target_os = "macos")]
mod imp {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication, NSWorkspace};

    #[derive(Clone, Debug, PartialEq)]
    pub struct FrontApp {
        pub pid: i32,
        pub name: String,
        pub bundle_id: Option<String>,
    }

    pub fn front() -> Option<FrontApp> {
        let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        Some(FrontApp {
            pid: app.processIdentifier(),
            name: app
                .localizedName()
                .map(|s| s.to_string())
                .unwrap_or_default(),
            bundle_id: app.bundleIdentifier().map(|s| s.to_string()),
        })
    }

    /// 把某个进程切回前台。返回是否发出去了（**不保证已经切过去**，见 activate_and_wait）。
    ///
    /// 带 `ActivateIgnoringOtherApps`：macOS 14+ 的协作式激活下，空选项常常返回 true
    /// 却不真切前台（要前台 app 主动让出），字就打进错误的窗口。
    pub fn activate(pid: i32) -> bool {
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) else {
            return false;
        };
        #[allow(deprecated)]
        app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps)
    }

    /// 切前台并**等它真的到前台**（轮询 `front()` 的 pid，最多 `timeout_ms`）。
    /// 返回最终是否对上了。打字前用这个，别发完 activate 睡一觉就打。
    pub fn activate_and_wait(pid: i32, timeout_ms: u64) -> bool {
        if front().map(|f| f.pid) == Some(pid) {
            return true;
        }
        if !activate(pid) {
            return false;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            if front().map(|f| f.pid) == Some(pid) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    pub fn self_pid() -> i32 {
        std::process::id() as i32
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    #[derive(Clone, Debug, PartialEq)]
    pub struct FrontApp {
        pub pid: i32,
        pub name: String,
        pub bundle_id: Option<String>,
    }
    pub fn front() -> Option<FrontApp> {
        None
    }
    pub fn activate(_pid: i32) -> bool {
        false
    }
    pub fn activate_and_wait(_pid: i32, _timeout_ms: u64) -> bool {
        false
    }
    pub fn self_pid() -> i32 {
        std::process::id() as i32
    }
}

pub use imp::{activate, activate_and_wait, front, self_pid, FrontApp};
