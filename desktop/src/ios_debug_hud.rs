//! iOS 绿色多行调试 HUD 叠层。
//!
//! 在 winit/wgpu(Metal)app 的左上角叠一层半透明黑底、绿色等宽字的 `UILabel`,
//! 多行、置顶、**不吃触摸**(`userInteractionEnabled = false`,触摸穿透回 winit view)。
//!
//! 为什么叠在 winit 的 `UIView` 之上而不是 key window:winit iOS 把 `CAMetalLayer`
//! 挂在它自己的那个 `UIView` 的 `.layer` 上,wgpu 往这一层画。CAMetalLayer 是该 view
//! 的**根层**,任何作为该 view **兄弟子视图(subview)**后加进去的 UIView 都在根层之上,
//! 因此可见。直接加到 key window 也行(window 是 view 的祖先),但复用 `ios_textbar.rs`
//! 同法——从 `raw_window_handle` 拿 winit 的 `ui_view` 再 `addSubview`——最稳、和现有叠层
//! 同一坐标系,故采用之。
//!
//! 线程:UIKit 全部对象必须在主线程创建/更新,靠 `MainThreadMarker` 在编译期/运行期把关。

use objc2::rc::Retained;
use objc2_foundation::{CGPoint, CGRect, CGSize, MainThreadMarker, NSString};
// 注意:UIEdgeInsets 由 objc2-ui-kit 提供(不是 foundation),需 "UIGeometry" feature;
// UIFontWeightRegular / monospacedSystemFontOfSize_weight 需 "UIFontDescriptor" feature。
use objc2_ui_kit::{
    NSTextAlignment, UIColor, UIEdgeInsets, UIFont, UIFontWeightRegular, UILabel, UIView,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// 左上角绿色多行调试 HUD。
///
/// 持有 `Retained<UILabel>` 保活——只要 `DebugHud` 在,label 就不会被释放、不会从父
/// view 掉下来。Drop 时(连带 Retained 引用计数归零)label 自动从父视图移除并销毁。
pub struct DebugHud {
    label: Retained<UILabel>,
    /// 主线程标记,保证后续 `set_text` 也在主线程(本类型因此 !Send/!Sync,符合 UIKit 约束)。
    mtm: MainThreadMarker,
    /// 顶部安全区内边距(逻辑点),布局时避开刘海/灵动岛。
    top_inset: f64,
}

impl DebugHud {
    /// 创建并挂载 HUD。必须在主线程调用。失败(非主线程 / 拿不到 winit UIView)返回 `None`。
    pub fn new(window: &Window) -> Option<Self> {
        // 主线程把关:非主线程直接 None,绝不在后台线程碰 UIKit。
        let mtm = MainThreadMarker::new()?;

        // 从 winit 拿它的 UIView(CAMetalLayer 就挂在这个 view 上)。
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::UiKit(h) = handle.as_raw() else {
            return None;
        };
        // SAFETY: winit 保证窗口存活期间该指针是有效 UIView。
        let ui_view: &UIView = unsafe { &*(h.ui_view.as_ptr() as *const UIView) };

        // 顶部安全区:有刘海/灵动岛时用 safeAreaInsets.top,否则给个保底 60 点避开状态栏。
        let insets: UIEdgeInsets = ui_view.safeAreaInsets();
        let top_inset = if insets.top > 0.0 { insets.top } else { 60.0 };

        let label = unsafe { UILabel::new(mtm) };

        unsafe {
            // 绿色文字。
            label.setTextColor(Some(&UIColor::greenColor()));
            // 等宽字体(常规字重),13 点。等宽利于对齐数值列。
            let font = UIFont::monospacedSystemFontOfSize_weight(13.0, UIFontWeightRegular);
            label.setFont(Some(&font));
            // 多行:0 = 不限行数。
            label.setNumberOfLines(0);
            // 左对齐。
            label.setTextAlignment(NSTextAlignment::Left);
            // 不吃触摸——触摸穿透回 winit view(否则会挡住游戏输入)。
            label.setUserInteractionEnabled(false);
        }

        // 半透明黑底(α=0.45),让绿字在任意画面上都看得清。
        let bg = unsafe { UIColor::colorWithRed_green_blue_alpha(0.0, 0.0, 0.0, 0.45) };
        label.setBackgroundColor(Some(&bg));

        // 初始固定 frame:左上角,避开刘海。后续 set_text 不再反复 sizeToFit/setFrame 触发重排。
        label.setFrame(initial_frame(top_inset));

        // ★ 默认隐藏:避免半透明 UILabel 叠在全屏 CAMetalLayer 上破坏 iOS Direct-to-Display
        //   直出合成(迫使 backboardd 持续介入整屏 Alpha 混合导致发热)。三指单击屏幕可切换显隐。
        label.setHidden(true);

        // 加到 winit 的 UIView 之上(CAMetalLayer 之上),HUD 即可见。
        unsafe { ui_view.addSubview(&label) };

        Some(Self {
            label,
            mtm,
            top_inset,
        })
    }

    /// 更新 HUD 文本。必须在主线程调用(由 `self.mtm` 在类型层面保证调用者持有标记)。
    ///
    /// 使用固定 frame,不再每帧调用 `sizeToFit()` / `setFrame()`,消除 UIKit 布局重排开销。
    pub fn set_text(&self, text: &str) {
        let _ = self.mtm; // 显式说明:本方法依赖 self 仍处于主线程上下文。
        let _ = self.top_inset;
        let ns = NSString::from_str(text);
        unsafe { self.label.setText(Some(&ns)) };
    }

    /// 显示 / 隐藏 HUD(不销毁,随时可再显示)。
    pub fn set_visible(&self, visible: bool) {
        self.label.setHidden(!visible);
    }
}

/// HUD 固定 frame:左上角,y 避开刘海,给足 6 行等宽绿字空间,避免运行期反复重排。
fn initial_frame(top_inset: f64) -> CGRect {
    CGRect {
        origin: CGPoint { x: 8.0, y: top_inset },
        size: CGSize {
            width: 340.0,
            height: 126.0,
        },
    }
}

// ───────────────────────── 设备热状态(温度的公开代理)─────────────────────────
// iOS 不暴露真实摄氏度,公开 API 只有 NSProcessInfo.thermalState(正常/偏热/过热/严重)。
// 用 objc2 的 msg_send FFI 直取,免给 objc2-foundation 加 NSProcessInfo feature。任意线程可调。
/// 原始热状态枚举值:0=Nominal(正常), 1=Fair(偏热), 2=Serious(过热), 3=Critical(严重)。
pub fn thermal_state_raw() -> isize {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    unsafe {
        let pi: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
        msg_send![pi, thermalState]
    }
}

pub fn thermal_state() -> &'static str {
    match thermal_state_raw() {
        0 => "正常", // Nominal
        1 => "偏热", // Fair
        2 => "过热", // Serious
        3 => "严重", // Critical
        _ => "未知",
    }
}

// ───────────────────────── 网络状态(长间隔缓存,避免主线程高频同步 IPC)─────────────────────────
// 原实现每 0.5 秒在主线程同步 Create+GetFlags+Release SCNetworkReachability,
// 频繁阻塞主线程与 configd 通信。这里改为 30 秒缓存,且仅在 HUD 可见时才会读取。
mod net {
    use std::os::raw::{c_char, c_int, c_void};
    use std::ptr;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    type SCNetworkReachabilityRef = *const c_void;
    type Flags = u32;

    const REACHABLE: Flags = 1 << 1;
    const CONNECTION_REQUIRED: Flags = 1 << 2;
    const CONNECTION_ON_TRAFFIC: Flags = 1 << 3;
    const INTERVENTION_REQUIRED: Flags = 1 << 4;
    const CONNECTION_ON_DEMAND: Flags = 1 << 5;
    const IS_WWAN: Flags = 1 << 18; // 仅 iOS:蜂窝
    const CACHE_TTL: Duration = Duration::from_secs(30);

    static CACHED: Mutex<Option<(Instant, &'static str)>> = Mutex::new(None);

    #[link(name = "SystemConfiguration", kind = "framework")]
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn SCNetworkReachabilityCreateWithName(
            allocator: *const c_void,
            nodename: *const c_char,
        ) -> SCNetworkReachabilityRef;
        fn SCNetworkReachabilityGetFlags(target: SCNetworkReachabilityRef, flags: *mut Flags) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    fn parse(flags: Flags) -> &'static str {
        let reachable = flags & REACHABLE != 0;
        let needs_conn = flags & CONNECTION_REQUIRED != 0;
        let auto_conn = (flags & (CONNECTION_ON_TRAFFIC | CONNECTION_ON_DEMAND)) != 0
            && (flags & INTERVENTION_REQUIRED) == 0;
        if !(reachable && (!needs_conn || auto_conn)) {
            return "离线";
        }
        if flags & IS_WWAN != 0 {
            "蜂窝"
        } else {
            "WiFi"
        }
    }

    fn query_once() -> &'static str {
        let host = b"8.8.8.8\0".as_ptr() as *const c_char;
        unsafe {
            let r = SCNetworkReachabilityCreateWithName(ptr::null(), host);
            if r.is_null() {
                return "离线";
            }
            let mut flags: Flags = 0;
            let ok = SCNetworkReachabilityGetFlags(r, &mut flags as *mut _);
            CFRelease(r as *const c_void);
            let _ = c_int::from(0);
            if ok == 0 {
                "离线"
            } else {
                parse(flags)
            }
        }
    }

    /// 当前网络状态:"离线" | "蜂窝" | "WiFi"(30 秒缓存,免主线程高频同步系统调用)。
    pub fn status() -> &'static str {
        let now = Instant::now();
        if let Ok(guard) = CACHED.lock() {
            if let Some((ts, val)) = *guard {
                if now.duration_since(ts) < CACHE_TTL {
                    return val;
                }
            }
        }
        let val = query_once();
        if let Ok(mut guard) = CACHED.lock() {
            *guard = Some((now, val));
        }
        val
    }
}

pub fn network_status() -> &'static str {
    net::status()
}
