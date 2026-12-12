//! 开机启动。macOS 走用户级 LaunchAgent，其它平台先明确报「不支持」，
//! 不假装成功 —— 界面上的开关拨回去比默默无效好。

use anyhow::{anyhow, Result};

pub const LABEL: &str = "com.tankxu.firevibe";

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::path::PathBuf;

    fn plist_path() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("找不到 home 目录"))?;
        Ok(home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist")))
    }

    pub fn enabled() -> bool {
        plist_path().map(|p| p.exists()).unwrap_or(false)
    }

    /// plist 里的内容要放进 XML 文本，路径里的 `&` `<` `>` `"` `'` 必须转义，
    /// 不然写出来的是个坏 plist，launchd 直接不认、开机启动静默失效。
    fn xml_escape(s: &str) -> String {
        let mut o = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '&' => o.push_str("&amp;"),
                '<' => o.push_str("&lt;"),
                '>' => o.push_str("&gt;"),
                '"' => o.push_str("&quot;"),
                '\'' => o.push_str("&apos;"),
                _ => o.push(c),
            }
        }
        o
    }

    fn plist_body(exe: &str) -> String {
        let exe = xml_escape(exe);
        // 界面型 app 交给 launchd 直接跑二进制即可；RunAtLoad 只在登录时拉一次
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><false/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#
        )
    }

    /// 开着开机启动、但 plist 里记的可执行文件路径已经不是现在这个（app 被挪过、
    /// 升级装到了别的位置、或者当初在开发目录里启用的）→ 重写成当前路径。
    /// 不然登录时 launchd 去拉一个不存在的路径，静默起不来，而设置页开关看着还是开的。
    /// 启动时调一次即可；返回是否重写了。
    pub fn refresh_if_stale() -> bool {
        let Ok(path) = plist_path() else { return false };
        if !path.exists() {
            return false;
        }
        let Ok(exe) = std::env::current_exe() else { return false };
        let want = plist_body(&exe.to_string_lossy());
        match std::fs::read_to_string(&path) {
            Ok(cur) if cur == want => false,
            _ => {
                if std::fs::write(&path, want).is_ok() {
                    eprintln!("[autostart] 开机启动的路径已过期，重写为 {}", exe.display());
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn set(on: bool) -> Result<()> {
        let path = plist_path()?;
        if !on {
            if path.exists() {
                // 先卸载再删，免得留个僵尸 job
                let _ = std::process::Command::new("launchctl")
                    .args([
                        "bootout",
                        &format!("gui/{}", uid()),
                        path.to_str().unwrap_or(""),
                    ])
                    .status();
                std::fs::remove_file(&path)?;
            }
            return Ok(());
        }
        let exe = std::env::current_exe()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let plist = plist_body(&exe.to_string_lossy());
        std::fs::write(&path, plist)?;
        let _ = std::process::Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{}", uid()),
                path.to_str().unwrap_or(""),
            ])
            .status();
        Ok(())
    }

    #[cfg(test)]
    pub fn plist_body_for_test(exe: &str) -> String {
        plist_body(exe)
    }

    fn uid() -> u32 {
        // SAFETY: getuid 永远成功，没有副作用
        unsafe { libc::getuid() }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    pub fn enabled() -> bool {
        false
    }
    pub fn set(_on: bool) -> Result<()> {
        Err(anyhow!("这个平台还没做开机启动"))
    }
    pub fn refresh_if_stale() -> bool {
        false
    }
}

pub use imp::{enabled, refresh_if_stale, set};

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn plist_escapes_path() {
        let b = super::imp::plist_body_for_test("/Volumes/Tank's SSD/A&B <x>.app/FireVibe");
        assert!(b.contains("<string>/Volumes/Tank&apos;s SSD/A&amp;B &lt;x&gt;.app/FireVibe</string>"));
        assert!(!b.contains("A&B"));
    }
}
