//! 远程操控：把一组鼠标 / 键盘动作注入本机 GUI（远程协助式操作）。
//!
//! 只在 Windows 上实现（应用进程本体调用 `SendInput`，不经过命令沙箱）。
//! 坐标是主显示器上的像素坐标，内部按主屏分辨率映射为 SendInput 的绝对
//! 坐标（0～65535）；多显示器暂只支持主屏。文本输入走 KEYEVENTF_UNICODE，
//! 可直接输入中文等 Unicode 文本。
//!
//! 系统级限制（如实记录，不假装解决）：UAC 管理员弹窗与登录界面运行在
//! Windows 安全桌面上，本进程注入的输入到不了那里，那一步必须由主人在
//! 电脑上亲自点；同理，权限高于本进程的窗口也可能挡住注入（UIPI）。
//!
//! 权限门控在调用方（agent API）：仅「完全控制」生效时才允许调用本模块。

use serde::Deserialize;

/// 一次调用最多执行的动作数，防止单请求长时间占用输入队列。
pub const MAX_ACTIONS: usize = 64;
/// 单个文本动作最多输入的字符数。
pub const MAX_TEXT_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

/// 一个输入动作（JSON 以 `type` 区分）。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputAction {
    /// 鼠标移动到主屏坐标 (x, y)。
    MouseMove { x: i32, y: i32 },
    /// 单击；带 x/y 时先移动到该坐标再点。
    Click {
        #[serde(default)]
        button: MouseButton,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    /// 双击；带 x/y 时先移动到该坐标再点。
    DoubleClick {
        #[serde(default)]
        button: MouseButton,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    /// 滚轮滚动 dy 个刻度（正数向上、负数向下）；带 x/y 时先移动到该坐标。
    Scroll {
        dy: i32,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    /// 按键或组合键，如 "enter"、"esc"、"ctrl+l"、"ctrl+shift+t"、"alt+f4"。
    Key { keys: String },
    /// 输入一段 Unicode 文本。
    Text { text: String },
}

/// 注入失败的分类，供 API 层映射到 HTTP 状态码。
#[derive(Debug)]
pub enum InjectError {
    /// 请求内容不合法（400）。
    Invalid(String),
    /// 当前平台没有注入实现（501）。
    Unavailable(String),
    /// 注入被系统挡住或执行失败（500）。
    Failed(String),
}

/// 校验动作列表（平台无关，先于任何系统调用）。
pub fn validate(actions: &[InputAction]) -> Result<(), InjectError> {
    if actions.is_empty() {
        return Err(InjectError::Invalid("actions must not be empty".into()));
    }
    if actions.len() > MAX_ACTIONS {
        return Err(InjectError::Invalid(format!(
            "too many actions: {} (max {MAX_ACTIONS})",
            actions.len()
        )));
    }
    fn check_xy(x: i32, y: i32) -> Result<(), InjectError> {
        if !(0..=20_000).contains(&x) || !(0..=20_000).contains(&y) {
            return Err(InjectError::Invalid(format!(
                "coordinates out of range: ({x}, {y})"
            )));
        }
        Ok(())
    }
    for action in actions {
        match action {
            InputAction::MouseMove { x, y } => check_xy(*x, *y)?,
            InputAction::Click { x, y, .. } | InputAction::DoubleClick { x, y, .. } => {
                if let (Some(x), Some(y)) = (x, y) {
                    check_xy(*x, *y)?;
                }
            }
            InputAction::Scroll { dy, x, y } => {
                if !(-100..=100).contains(dy) {
                    return Err(InjectError::Invalid(format!(
                        "scroll dy out of range: {dy}"
                    )));
                }
                if let (Some(x), Some(y)) = (x, y) {
                    check_xy(*x, *y)?;
                }
            }
            InputAction::Key { keys } => {
                parse_key_combo(keys)?;
            }
            InputAction::Text { text } => {
                if text.chars().count() > MAX_TEXT_CHARS {
                    return Err(InjectError::Invalid(format!(
                        "text too long (max {MAX_TEXT_CHARS} characters)"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// 解析组合键字符串，返回 (虚拟键码, 是否扩展键) 列表：修饰键在前、主键在后。
/// 键码为 Win32 虚拟键码常量（VK_*），平台无关地放在这里以便校验与测试。
pub fn parse_key_combo(keys: &str) -> Result<Vec<(u16, bool)>, InjectError> {
    let tokens: Vec<String> = keys
        .split('+')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() || tokens.len() > 8 {
        return Err(InjectError::Invalid(format!("invalid key combo: {keys:?}")));
    }
    let mut out = Vec::with_capacity(tokens.len());
    for token in &tokens {
        out.push(
            vk_for_token(token)
                .ok_or_else(|| InjectError::Invalid(format!("unknown key: {token:?}")))?,
        );
    }
    Ok(out)
}

fn vk_for_token(token: &str) -> Option<(u16, bool)> {
    // (VK 码, 是否扩展键)。VK 码为 Win32 公开常量。
    let named = match token {
        "ctrl" | "control" => Some((0x11, false)), // VK_CONTROL
        "shift" => Some((0x10, false)),            // VK_SHIFT
        "alt" => Some((0x12, false)),              // VK_MENU
        "win" | "meta" | "super" => Some((0x5B, true)), // VK_LWIN
        "enter" | "return" => Some((0x0D, false)), // VK_RETURN
        "esc" | "escape" => Some((0x1B, false)),   // VK_ESCAPE
        "tab" => Some((0x09, false)),              // VK_TAB
        "space" => Some((0x20, false)),            // VK_SPACE
        "backspace" => Some((0x08, false)),        // VK_BACK
        "delete" | "del" => Some((0x2E, true)),    // VK_DELETE
        "insert" | "ins" => Some((0x2D, true)),    // VK_INSERT
        "home" => Some((0x24, true)),              // VK_HOME
        "end" => Some((0x23, true)),               // VK_END
        "pageup" | "pgup" => Some((0x21, true)),   // VK_PRIOR
        "pagedown" | "pgdn" => Some((0x22, true)), // VK_NEXT
        "up" => Some((0x26, true)),                // VK_UP
        "down" => Some((0x28, true)),              // VK_DOWN
        "left" => Some((0x25, true)),              // VK_LEFT
        "right" => Some((0x27, true)),             // VK_RIGHT
        "capslock" => Some((0x14, false)),         // VK_CAPITAL
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    if let Some(rest) = token.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=12).contains(&n) {
                return Some((0x70 + n - 1, false)); // VK_F1..
            }
        }
        return None;
    }
    let mut chars = token.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphabetic() {
            return Some((c.to_ascii_uppercase() as u16, false));
        }
        if c.is_ascii_digit() {
            return Some((c as u16, false));
        }
    }
    None
}

/// 执行整组动作，返回成功执行的动作数。
pub fn inject(actions: &[InputAction]) -> Result<usize, InjectError> {
    validate(actions)?;
    #[cfg(windows)]
    {
        win::inject(actions)
    }
    #[cfg(not(windows))]
    {
        Err(InjectError::Unavailable(
            "input injection is only supported on Windows builds".into(),
        ))
    }
}

#[cfg(windows)]
mod win {
    use super::{InjectError, InputAction, MouseButton, parse_key_combo};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    const WHEEL_DELTA: i32 = 120;

    pub fn inject(actions: &[InputAction]) -> Result<usize, InjectError> {
        let (screen_w, screen_h) = primary_screen_size()?;
        let mut applied = 0usize;
        for action in actions {
            apply(action, screen_w, screen_h)?;
            applied += 1;
        }
        Ok(applied)
    }

    fn primary_screen_size() -> Result<(i32, i32), InjectError> {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        if w <= 0 || h <= 0 {
            return Err(InjectError::Failed(
                "no primary display available for input injection".into(),
            ));
        }
        Ok((w, h))
    }

    /// 像素坐标 → SendInput 绝对坐标（0～65535，按主屏尺寸映射）。
    fn to_absolute(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
        let map = |v: i32, size: i32| -> i32 {
            if size <= 1 {
                0
            } else {
                ((i64::from(v) * 65535) / i64::from(size - 1)).clamp(0, 65535) as i32
            }
        };
        (map(x, w), map(y, h))
    }

    fn mouse(flags: u32, dx: i32, dy: i32, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn keyboard(vk: u16, scan: u16, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send(inputs: &[INPUT]) -> Result<(), InjectError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            return Err(InjectError::Failed(
                "SendInput was blocked or only partially applied; a secure desktop \
                 (UAC prompt or sign-in screen) or a higher-privilege window may be in front"
                    .into(),
            ));
        }
        Ok(())
    }

    fn move_to(x: i32, y: i32, w: i32, h: i32) -> Result<(), InjectError> {
        let (ax, ay) = to_absolute(x, y, w, h);
        send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, ax, ay, 0)])
    }

    fn button_flags(button: MouseButton) -> (u32, u32) {
        match button {
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        }
    }

    fn apply(action: &InputAction, w: i32, h: i32) -> Result<(), InjectError> {
        match action {
            InputAction::MouseMove { x, y } => move_to(*x, *y, w, h),
            InputAction::Click { button, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    move_to(*x, *y, w, h)?;
                }
                let (down, up) = button_flags(*button);
                send(&[mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)])
            }
            InputAction::DoubleClick { button, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    move_to(*x, *y, w, h)?;
                }
                let (down, up) = button_flags(*button);
                send(&[mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)])?;
                std::thread::sleep(std::time::Duration::from_millis(50));
                send(&[mouse(down, 0, 0, 0), mouse(up, 0, 0, 0)])
            }
            InputAction::Scroll { dy, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    move_to(*x, *y, w, h)?;
                }
                let data = (dy * WHEEL_DELTA) as u32;
                send(&[mouse(MOUSEEVENTF_WHEEL, 0, 0, data)])
            }
            InputAction::Key { keys } => {
                let combo = parse_key_combo(keys)?;
                let mut inputs = Vec::with_capacity(combo.len() * 2);
                for (vk, ext) in &combo {
                    inputs.push(keyboard(
                        *vk,
                        0,
                        if *ext { KEYEVENTF_EXTENDEDKEY } else { 0 },
                    ));
                }
                for (vk, ext) in combo.iter().rev() {
                    let mut flags = KEYEVENTF_KEYUP;
                    if *ext {
                        flags |= KEYEVENTF_EXTENDEDKEY;
                    }
                    inputs.push(keyboard(*vk, 0, flags));
                }
                send(&inputs)
            }
            InputAction::Text { text } => {
                let mut inputs = Vec::with_capacity(text.encode_utf16().count() * 2);
                for unit in text.encode_utf16() {
                    inputs.push(keyboard(0, unit, KEYEVENTF_UNICODE));
                    inputs.push(keyboard(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
                for chunk in inputs.chunks(1024) {
                    send(chunk)?;
                }
                Ok(())
            }
        }
    }
}
