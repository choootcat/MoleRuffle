//! MoleRuffle 桌面/移动端原生壳(Windows / macOS / Linux / iOS)
//!
//! 一个最小化的 winit + wgpu 原生窗口,内嵌 Ruffle 引擎,
//! 开箱即把 `http://mole.61.com/Client.swf` 在线加载并进入游戏。
//!
//! 关键点:
//!   - tokio 运行时手动创建并在每个事件回调里 `enter()`,
//!     否则 reqwest 网络/裸 TCP socket 的异步任务跑不起来。
//!   - winit 事件循环必须在主线程(故 `main` 不用 `#[tokio::main]`)。
//!   - 摩尔庄园专属配置(spoof / base / socket 放行 / 中文字体 / 24 FPS 锁帧)全在 `moleruffle-core`。
//!   - iOS 低功耗机制:渲染分辨率封顶(~1360×794)、硬性 24 FPS 渲染节流、挂机自动降帧、
//!     thermalState 温控降频、切后台/遮挡暂停、HUD 默认隐藏(三指单击切换)。
//!   - iOS 交互增强:双指捏合缩放(1.0~3.0x)+双指平移、双指双击切换原比例/全屏铺满、
//!     原生 UIAlertController 中文拼音输入桥接。

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruffle_core::backend::navigator::{OwnedFuture, SocketMode};
use ruffle_core::events::{ImeEvent, MouseButton as RuffleButton, MouseWheelDelta};
#[cfg(target_os = "ios")]
use ruffle_core::events::{
    KeyDescriptor, KeyLocation, LogicalKey, NamedKey as RuffleNamedKey, PhysicalKey,
    TextControlCode,
};
use ruffle_core::{FloatDuration, Player, PlayerBuilder, PlayerEvent};
use ruffle_frontend_utils::backends::audio::CpalAudioBackend;
use ruffle_frontend_utils::backends::navigator::{ExternalNavigatorBackend, FutureSpawner};
use ruffle_frontend_utils::content::{ContentDescriptor, PlayingContent};
use ruffle_render::backend::ViewportDimensions;
use ruffle_render_wgpu::backend::WgpuRenderBackend;

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
// LogicalSize 只在桌面用(iOS 不设 inner_size,见 resumed)
#[cfg(not(target_os = "ios"))]
use winit::dpi::LogicalSize;
use winit::event::{
    ElementState, Ime, Modifiers, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use moleruffle_core as mole;

mod keymap;
/// iOS 纯触摸复制/粘贴工具条(原生 UIView 叠层)。
#[cfg(target_os = "ios")]
mod ios_textbar;
/// iOS 绿色多行调试 HUD(原生 UILabel 叠层,默认隐藏,三指单击切换)。
#[cfg(target_os = "ios")]
#[allow(dead_code)]
mod ios_debug_hud;
/// iOS 硬件加速子 `CAMetalLayer` 视口(双指缩放/平移不干扰 winit 布局与 HUD)。
#[cfg(target_os = "ios")]
mod ios_viewport;
/// iOS 原生中文拼音输入弹窗(`UIAlertController` + `UITextField`)。
#[cfg(target_os = "ios")]
mod ios_text_input;

/// winit 自定义事件:把 Ruffle 的异步任务(以及 iOS 原生输入结果)调度回主事件循环线程执行。
pub(crate) enum UserEvent {
    TaskPoll(async_task::Runnable),
    /// iOS 原生中文输入弹窗确认后发出的唤醒事件,让休眠中的主循环立刻注入文字。
    #[cfg(target_os = "ios")]
    TextInputReady,
}

/// Ruffle 的 `FutureSpawner`:把异步任务(网络 fetch、socket 等)
/// 通过事件循环代理调度回主线程逐步 poll。
#[derive(Clone)]
struct MoleExecutor {
    proxy: EventLoopProxy<UserEvent>,
}

impl<E: std::error::Error + 'static> FutureSpawner<E> for MoleExecutor {
    fn spawn(&self, future: OwnedFuture<(), E>) {
        let future = async move {
            if let Err(e) = future.await {
                tracing::error!("async task 出错: {e}");
            }
        };
        let proxy = self.proxy.clone();
        let schedule = move |runnable| {
            let _ = proxy.send_event(UserEvent::TaskPoll(runnable));
        };
        let (runnable, task) = async_task::spawn_local(future, schedule);
        task.detach();
        runnable.schedule();
    }
}

// ───────────────────────── 低功耗帧率 / 节流 / 分辨率常量 ─────────────────────────

/// 基础硬性渲染帧间隔下限(41ms ≈ 24 FPS),防止高刷屏/异步唤醒/短 Timer 击穿限帧。
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(41);
/// `ControlFlow::WaitUntil` 最小休眠下限,防止 `time_til_next_frame() == 0` 退化为 Poll 忙等。
const MIN_WAIT_FLOOR: Duration = Duration::from_millis(8);
/// 单指 `TouchPhase::Moved` 最小合并间隔(25ms ≈ 40Hz),消除 120Hz 触控拖动对主线程的刷屏唤醒。
const TOUCH_MOVE_INTERVAL: Duration = Duration::from_millis(25);

/// 静止挂机降帧阈值与间隔:30s 无输入→12 FPS,120s 无输入→5 FPS,触摸立即恢复 24 FPS。
const IDLE_LIGHT_SECS: u64 = 30;
const IDLE_DEEP_SECS: u64 = 120;
const IDLE_LIGHT_INTERVAL: Duration = Duration::from_millis(83);
const IDLE_DEEP_INTERVAL: Duration = Duration::from_millis(200);

/// iOS 系统热状态(`NSProcessInfo.thermalState`)联动降帧间隔:Fair=20 FPS,Serious/Critical=12 FPS。
#[cfg(target_os = "ios")]
const THERMAL_FAIR_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(target_os = "ios")]
const THERMAL_SERIOUS_INTERVAL: Duration = Duration::from_millis(83);

/// iOS 有效舞台渲染清晰度封顶(约 1.42× 源美术 960×560):
///   - 默认保持原始 960:560 宽高比(不变扁),按屏幕宽高比等比算出 drawable 尺寸,
///     确保其中的有效舞台像素不超过 ~1360×794(交由 Metal CAMetalLayer 硬件双线性缩放上屏);
///   - 双指双击切换“全屏铺满拉伸”时,直接按 ~1360×794 渲染无黑边,由 CAMetalLayer 硬件铺满。
#[cfg(target_os = "ios")]
const IOS_MAX_STAGE_W: f64 = 1360.0;
#[cfg(target_os = "ios")]
const IOS_MAX_STAGE_H: f64 = 794.0;

/// 双指捏合缩放倍率范围。
const ZOOM_MIN: f64 = 1.0;
const ZOOM_MAX: f64 = 3.0;

/// 自适应内存守卫阈值(iOS)与冷却间隔(延长至 40s/15s,避免反复全量重建 SwapChain 造成功耗尖峰)。
#[cfg(target_os = "ios")]
const MEM_SOFT_FLOOR_MB: u64 = 1500;
#[cfg(target_os = "ios")]
const MEM_URGENT_MB: u64 = 700;
#[cfg(target_os = "ios")]
const MEM_TRIM_SOFT_COOLDOWN_SECS: u64 = 40;
#[cfg(target_os = "ios")]
const MEM_TRIM_URGENT_COOLDOWN_SECS: u64 = 15;

/// 内嵌的 Ruffle 引擎 git rev(pin 在 Cargo.toml;ruffle_core 不导出库版本常量,故硬编码)。给 HUD 显示。
#[cfg(target_os = "ios")]
const RUFFLE_REV: &str = "Ruffle @304a3c9";

// ───────────────────────── 多指手势状态机 ─────────────────────────

/// 统一管理单指点击/拖动(含节流)、双指捏合缩放与平移、双指双击切换铺满、三指单击切换 HUD。
struct TouchGestures {
    /// 当前按在屏幕上的所有触点:(touch_id, screen_x_px, screen_y_px)。
    active: Vec<(u64, f64, f64)>,
    /// 本次触摸序列中同时按下的最大手指数(从 0 指开始直到全部抬手归零)。
    max_fingers: usize,
    /// 本次触摸序列起始时间。
    gesture_start: Option<Instant>,
    /// 本次序列是否进入过多指模式(进入后屏蔽残余单指事件,避免抬手误触游戏按钮)。
    in_multi: bool,
    /// 当前是否已向 Ruffle 发送了单指 MouseDown(进入多指时需立刻释放防按钮卡死)。
    single_down: bool,
    /// 上次转发单指 `MouseMove` 的时刻(用于 25ms 节流)。
    last_move_sent: Instant,
    /// 双指手势是否发生过明显捏合/拖动(区分捏合平移与双指轻点)。
    two_finger_moved: bool,
    two_finger_start_dist: f64,
    two_finger_start_mid: (f64, f64),
    prev_pinch_dist: f64,
    prev_pinch_mid: (f64, f64),
    /// 上一次“双指轻点”完成时刻(450ms 内再来一次即判定为双指双击)。
    last_two_finger_tap: Option<Instant>,
    /// 三指手势是否发生过明显移动(区分三指单击与误拖)。
    three_finger_moved: bool,
    three_finger_anchor: (f64, f64),
}

impl TouchGestures {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            active: Vec::with_capacity(4),
            max_fingers: 0,
            gesture_start: None,
            in_multi: false,
            single_down: false,
            last_move_sent: now - TOUCH_MOVE_INTERVAL,
            two_finger_moved: false,
            two_finger_start_dist: 0.0,
            two_finger_start_mid: (0.0, 0.0),
            prev_pinch_dist: 0.0,
            prev_pinch_mid: (0.0, 0.0),
            last_two_finger_tap: None,
            three_finger_moved: false,
            three_finger_anchor: (0.0, 0.0),
        }
    }

    fn upsert(&mut self, id: u64, x: f64, y: f64) {
        if let Some(slot) = self.active.iter_mut().find(|(tid, _, _)| *tid == id) {
            slot.1 = x;
            slot.2 = y;
        } else {
            self.active.push((id, x, y));
        }
    }

    fn remove(&mut self, id: u64) {
        self.active.retain(|(tid, _, _)| *tid != id);
    }

    fn two_finger_metrics(&self) -> Option<(f64, (f64, f64))> {
        if self.active.len() < 2 {
            return None;
        }
        let (_, x0, y0) = self.active[0];
        let (_, x1, y1) = self.active[1];
        let dist = ((x1 - x0).hypot(y1 - y0)).max(1.0);
        let mid = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
        Some((dist, mid))
    }

    fn centroid(&self) -> (f64, f64) {
        if self.active.is_empty() {
            return (0.0, 0.0);
        }
        let n = self.active.len() as f64;
        let sx: f64 = self.active.iter().map(|(_, x, _)| *x).sum();
        let sy: f64 = self.active.iter().map(|(_, _, y)| *y).sum();
        (sx / n, sy / n)
    }

    fn reset_sequence(&mut self) {
        self.max_fingers = 0;
        self.gesture_start = None;
        self.in_multi = false;
        self.single_down = false;
        self.two_finger_moved = false;
        self.two_finger_start_dist = 0.0;
        self.prev_pinch_dist = 0.0;
        self.three_finger_moved = false;
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    runtime: tokio::runtime::Runtime,
    /// 注意字段声明顺序(Drop 顺序):`player` 内部持有 `wgpu::Surface`,必须声明在
    /// `metal_viewport` 与 `window` 之前,保证退出时先释放 Surface 再销毁 CAMetalLayer/Window。
    player: Option<Arc<Mutex<Player>>>,
    #[cfg(target_os = "ios")]
    metal_viewport: Option<ios_viewport::MetalViewport>,
    window: Option<Arc<Window>>,
    mouse_pos: PhysicalPosition<f64>,
    modifiers: Modifiers,
    last_tick: Instant,
    /// 上次请求重绘时刻(用于硬性 24/20/12/5 FPS 节流)。
    last_render: Instant,
    /// 最近一次用户交互时刻(用于静止挂机 30s/120s 自动降帧)。
    last_input: Instant,
    /// 是否已完成过首帧渲染(仅首帧前允许 user_event 兜底 request_redraw,之后彻底关闭)。
    first_frame_drawn: bool,
    frames: u64,
    /// 前后台/遮挡暂停状态:任一为 true 时停止 tick、render、音频并切 ControlFlow::Wait。
    is_suspended: bool,
    is_occluded: bool,
    player_paused: bool,
    /// 上次主动重置纹理池的时刻,限频用(40s/15s 冷却)。
    #[cfg(target_os = "ios")]
    last_pool_trim: Instant,
    /// 上次内存守卫/HUD/热状态检查时刻。
    #[cfg(target_os = "ios")]
    last_mem_check: Instant,
    /// 缓存的 iOS 系统热状态原始值(0=Nominal, 1=Fair, 2=Serious, 3=Critical)。
    #[cfg(target_os = "ios")]
    cached_thermal: isize,
    /// 上次同步给引擎的绘制尺寸(Ruffle viewport 像素)。
    viewport: (u32, u32),
    /// 上次同步的屏幕物理像素尺寸(用于检测旋转/安全区布局变化后同步子 CAMetalLayer)。
    screen_px: (u32, u32),
    /// 画面手势缩放倍率(1.0~3.0)与中心偏移量(全屏物理像素)。
    zoom_scale: f64,
    pan_x: f64,
    pan_y: f64,
    /// 全屏铺满拉伸开关:false=默认原始 960:560 比例(不变扁),true=全屏拉伸消除黑边(双指双击切换)。
    stretch_fill: bool,
    /// 多指手势状态机。
    gestures: TouchGestures,
    /// 软键盘请求标志 + 打开代数(来自 MoleUiBackend),用于按需开关输入法/iOS 原生输入弹窗。
    kbd: Option<Arc<AtomicBool>>,
    kbd_gen: Option<Arc<AtomicU64>>,
    kbd_on: bool,
    last_kbd_gen: u64,
    /// iOS 纯触摸复制/粘贴工具条(文本框聚焦时显示)。
    #[cfg(target_os = "ios")]
    textbar: Option<ios_textbar::TextBar>,
    /// 渲染后端 + GPU 名(build_player 时从 wgpu adapter 抓,给 HUD 显示)。
    #[cfg(target_os = "ios")]
    render_api: String,
    /// 上次 HUD 取样时的渲染帧数,用于算实时 FPS。
    #[cfg(target_os = "ios")]
    last_hud_frames: u64,
    /// iOS 绿色调试 HUD(默认隐藏,三指单击屏幕切换显示/隐藏)。
    #[cfg(target_os = "ios")]
    hud: Option<ios_debug_hud::DebugHud>,
    #[cfg(target_os = "ios")]
    hud_visible: bool,
}

/// 进入 tokio 运行时上下文(reqwest / socket 异步依赖它)。
macro_rules! enter_runtime {
    ($self:ident) => {
        let _guard = $self.runtime.enter();
    };
}

/// 屏幕/窗口物理像素尺寸。
///
/// iOS 用 `outer_size`(整个全屏 view),**不要**用 `inner_size`(安全区,内缩且偏小):
/// winit iOS 的 `Touch.location` 是相对全屏 window 的坐标、CAMetalLayer 也是全屏。
/// 桌面用 `inner_size`(客户区,排除标题栏)。
fn surface_dims(window: &Window) -> (u32, u32) {
    #[cfg(target_os = "ios")]
    let s = window.outer_size();
    #[cfg(not(target_os = "ios"))]
    let s = window.inner_size();
    (s.width.max(1), s.height.max(1))
}

/// 计算喂给 wgpu SwapChain / Ruffle 引擎 viewport 的渲染尺寸。
///
/// - **iOS 默认模式 (`stretch_fill == false`)**:保持与屏幕完全一致的宽高比(不默认变扁),
///   同时按源舞台倍率封顶有效舞台分辨率在约 `1360×794`(约 1.42× 源美术 `960×560`),
///   由 Metal `CAMetalLayer` 硬件双线性缩放上屏,GPU 填充率与离屏显存大降 ~65%。
/// - **iOS 铺满模式 (`stretch_fill == true`)**:按精确 `960:560` 比例输出约 `1360×794`(无黑边),
///   由 `CAMetalLayer` 硬件拉伸铺满全屏。
/// - **桌面端**:直接用窗口物理像素。
fn render_dims(window: &Window, stretch_fill: bool) -> (u32, u32) {
    let (sw, sh) = surface_dims(window);
    #[cfg(target_os = "ios")]
    {
        let sw_f = sw as f64;
        let sh_f = sh as f64;
        let stage_aspect = mole::STAGE_WIDTH as f64 / mole::STAGE_HEIGHT as f64;
        if stretch_fill {
            let h = sh_f.min(IOS_MAX_STAGE_H);
            let w = (h * stage_aspect).min(IOS_MAX_STAGE_W).min(sw_f);
            let h = (w / stage_aspect).min(sh_f);
            return ((w.round() as u32).max(1), (h.round() as u32).max(1));
        }
        // ShowAll 下舞台受限于屏幕较窄边:先算舞台在屏幕上的拟合高度,再算封顶缩放比
        let fit_h = sh_f.min(sw_f / stage_aspect);
        let scale = (IOS_MAX_STAGE_H / fit_h).min(1.0);
        let rw = (sw_f * scale).round() as u32;
        let rh = (sh_f * scale).round() as u32;
        (rw.max(1), rh.max(1))
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = stretch_fill;
        (sw, sh)
    }
}

/// wgpu Backend → 友好字符串(给 HUD"渲染 API"行)。
#[cfg(target_os = "ios")]
fn backend_str(b: wgpu::Backend) -> &'static str {
    match b {
        wgpu::Backend::Metal => "Metal",
        wgpu::Backend::Vulkan => "Vulkan",
        wgpu::Backend::Dx12 => "Direct3D 12",
        wgpu::Backend::Gl => "OpenGL/GLES",
        wgpu::Backend::BrowserWebGpu => "WebGPU",
        wgpu::Backend::Noop => "Noop",
    }
}
#[cfg(not(target_os = "ios"))]
fn backend_str(b: wgpu::Backend) -> String {
    format!("{b:?}")
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>) -> anyhow::Result<Self> {
        let mut rt_builder = tokio::runtime::Builder::new_multi_thread();
        // iOS 仅用于少量 HTTP 资源拉取与 1-2 条游戏 TCP 连接,限制 2 个工作线程减少唤醒与栈占用
        #[cfg(target_os = "ios")]
        rt_builder.worker_threads(2).max_blocking_threads(2);
        let runtime = rt_builder.enable_all().build()?;

        #[cfg(target_os = "ios")]
        ios_text_input::set_wake_proxy(proxy.clone());

        let now = Instant::now();
        Ok(Self {
            proxy,
            runtime,
            player: None,
            #[cfg(target_os = "ios")]
            metal_viewport: None,
            window: None,
            mouse_pos: PhysicalPosition::new(0.0, 0.0),
            modifiers: Modifiers::default(),
            last_tick: now,
            last_render: now - MIN_FRAME_INTERVAL,
            last_input: now,
            first_frame_drawn: false,
            frames: 0,
            is_suspended: false,
            is_occluded: false,
            player_paused: false,
            #[cfg(target_os = "ios")]
            last_pool_trim: now,
            #[cfg(target_os = "ios")]
            last_mem_check: now,
            #[cfg(target_os = "ios")]
            cached_thermal: 0,
            viewport: (0, 0),
            screen_px: (0, 0),
            zoom_scale: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            stretch_fill: false,
            gestures: TouchGestures::new(),
            kbd: None,
            kbd_gen: None,
            kbd_on: false,
            last_kbd_gen: 0,
            #[cfg(target_os = "ios")]
            textbar: None,
            #[cfg(target_os = "ios")]
            render_api: String::from("?"),
            #[cfg(target_os = "ios")]
            last_hud_frames: 0,
            #[cfg(target_os = "ios")]
            hud: None,
            #[cfg(target_os = "ios")]
            hud_visible: false,
        })
    }

    fn build_player(
        &self,
        window: Arc<Window>,
        #[cfg(target_os = "ios")] metal_viewport: Option<&ios_viewport::MetalViewport>,
    ) -> (Arc<Mutex<Player>>, Arc<AtomicBool>, Arc<AtomicU64>, String) {
        let (width, height) = render_dims(&window, self.stretch_fill);

        // 自建 wgpu device:
        //   ① iOS 使用 PowerPreference::LowPower + MemoryHints::MemoryUsage 降功耗/省分配器冗余;
        //   ② max_texture_dimension_2d 封顶 4096 挡病态超大纹理;
        //   ③ iOS 若已创建子 CAMetalLayer,通过 CoreAnimationLayer 绑定以支持零显存硬件缩放平移。
        let (renderer, render_api) = {
            use ruffle_render_wgpu::backend::create_wgpu_instance;
            use ruffle_render_wgpu::descriptors::Descriptors;
            use ruffle_render_wgpu::target::SwapChainTarget;

            let instance =
                create_wgpu_instance(wgpu::Backends::PRIMARY, wgpu::BackendOptions::default());
            let surface = unsafe {
                #[cfg(target_os = "ios")]
                let target = if let Some(vp) = metal_viewport {
                    wgpu::SurfaceTargetUnsafe::CoreAnimationLayer(vp.raw_layer_ptr())
                } else {
                    wgpu::SurfaceTargetUnsafe::from_window(window.as_ref())
                        .expect("创建 wgpu surface target 失败")
                };
                #[cfg(not(target_os = "ios"))]
                let target = wgpu::SurfaceTargetUnsafe::from_window(window.as_ref())
                    .expect("创建 wgpu surface target 失败");

                instance
                    .create_surface_unsafe(target)
                    .expect("创建 wgpu surface 失败")
            };

            #[cfg(target_os = "ios")]
            let power_pref = wgpu::PowerPreference::LowPower;
            #[cfg(not(target_os = "ios"))]
            let power_pref = wgpu::PowerPreference::HighPerformance;

            let adapter = futures::executor::block_on(instance.request_adapter(
                &wgpu::RequestAdapterOptions {
                    power_preference: power_pref,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                },
            ))
            .expect("无可用 GPU 适配器");

            let info = adapter.get_info();
            let render_api = format!("{} · {}", backend_str(info.backend), info.name);

            let mut limits = wgpu::Limits::downlevel_webgl2_defaults();
            limits = limits.using_resolution(adapter.limits());
            limits = limits.using_alignment(adapter.limits());
            limits.max_uniform_buffer_binding_size =
                adapter.limits().max_uniform_buffer_binding_size;
            limits.max_inter_stage_shader_components =
                adapter.limits().max_inter_stage_shader_components;
            limits.max_color_attachments = 4;
            limits.max_texture_dimension_2d = limits.max_texture_dimension_2d.min(4096);

            let mut features = wgpu::Features::empty();
            for feature in [
                wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES,
                wgpu::Features::TEXTURE_COMPRESSION_BC,
                wgpu::Features::FLOAT32_FILTERABLE,
            ] {
                if adapter.features().contains(feature) {
                    features |= feature;
                }
            }

            let (device, queue) = futures::executor::block_on(adapter.request_device(
                &wgpu::DeviceDescriptor {
                    label: None,
                    required_features: features,
                    required_limits: limits,
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                },
            ))
            .expect("创建 wgpu device 失败");

            let descriptors = Descriptors::new(instance, adapter, device, queue);
            let target = SwapChainTarget::new(
                surface,
                &descriptors.adapter,
                (width, height),
                &descriptors.device,
            );
            let backend = WgpuRenderBackend::new(std::sync::Arc::new(descriptors), target)
                .expect("创建 wgpu 渲染后端失败");
            (backend, render_api)
        };

        let content = Rc::new(PlayingContent::DirectFile(ContentDescriptor::new_remote(
            mole::game_swf_url(),
        )));

        let navigator = ExternalNavigatorBackend::new(
            mole::game_base_url(),
            None,
            None,
            MoleExecutor {
                proxy: self.proxy.clone(),
            },
            None,
            false,
            HashSet::new(),
            SocketMode::Allow,
            content,
            mole::MoleNavigatorInterface,
        );
        // 保留本地资源缓存(CDN 思路):静态资源 SWF/图片缓存到磁盘
        let navigator = mole::CachingNavigator::new(navigator, mole::cache_dir());

        // 设备字体后端 + 软键盘标志/代数计数
        let ui = mole::MoleUiBackend::with_system_fonts();
        let kbd = ui.keyboard_flag();
        let kbd_gen = ui.keyboard_gen();
        let mut builder = PlayerBuilder::new()
            .with_renderer(renderer)
            .with_navigator(navigator)
            .with_ui(ui);
        match CpalAudioBackend::new(None) {
            Ok(audio) => builder = builder.with_audio(audio),
            Err(e) => tracing::warn!("无音频后端: {e}"),
        }
        builder = mole::apply_mole_settings(builder);
        // 保留磁盘存储后端:SharedObject(“记住账号”等)持久化到沙盒 Application Support
        builder = mole::attach_storage(builder);

        let player = builder.build();
        {
            let mut p = player.lock().expect("player lock");
            p.set_viewport_dimensions(ViewportDimensions {
                width,
                height,
                scale_factor: window.scale_factor(),
            });
            mole::set_mole_fonts(&mut p);
            p.fetch_root_movie(mole::GAME_SWF_URL.to_string(), vec![], Box::new(|_| {}));
        }
        (player, kbd, kbd_gen, render_api)
    }

    fn with_player<R>(&self, f: impl FnOnce(&mut Player) -> R) -> Option<R> {
        let player = self.player.as_ref()?;
        let mut guard = player.lock().expect("player lock");
        Some(f(&mut guard))
    }

    fn is_paused(&self) -> bool {
        self.is_suspended || self.is_occluded
    }

    /// 同步引擎/音频暂停状态:切后台或被遮挡时立刻停播省电并避免 iOS 后台 Metal 违规被杀。
    fn sync_pause_state(&mut self, el: &ActiveEventLoop) {
        let want_paused = self.is_paused();
        if want_paused == self.player_paused {
            return;
        }
        self.player_paused = want_paused;
        if want_paused {
            self.with_player(|p| p.set_is_playing(false));
            el.set_control_flow(ControlFlow::Wait);
            tracing::info!(
                "进入后台/遮挡暂停 (suspended={}, occluded={})",
                self.is_suspended,
                self.is_occluded
            );
        } else {
            let now = Instant::now();
            self.last_tick = now;
            self.last_render = now - MIN_FRAME_INTERVAL;
            self.last_input = now;
            self.with_player(|p| p.set_is_playing(true));
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            tracing::info!("恢复前台运行");
        }
    }

    /// 综合静止挂机时长与 iOS 系统热状态计算当前有效最小渲染帧间隔。
    fn effective_frame_interval(&self, now: Instant) -> Duration {
        let idle_secs = now.duration_since(self.last_input).as_secs();
        let idle_interval = if idle_secs >= IDLE_DEEP_SECS {
            IDLE_DEEP_INTERVAL
        } else if idle_secs >= IDLE_LIGHT_SECS {
            IDLE_LIGHT_INTERVAL
        } else {
            MIN_FRAME_INTERVAL
        };
        #[cfg(target_os = "ios")]
        let thermal_interval = match self.cached_thermal {
            1 => THERMAL_FAIR_INTERVAL,
            2 | 3 => THERMAL_SERIOUS_INTERVAL,
            _ => MIN_FRAME_INTERVAL,
        };
        #[cfg(not(target_os = "ios"))]
        let thermal_interval = MIN_FRAME_INTERVAL;

        idle_interval.max(thermal_interval)
    }

    /// 把全屏物理像素坐标 (sx, sy) 按当前 `zoom_scale` / `(pan_x, pan_y)` 与
    /// `render_dims` 反向映射到 Ruffle viewport 坐标空间,保证缩放与拉伸后按钮点击精确命中。
    fn screen_to_ruffle(&self, sx: f64, sy: f64) -> (f64, f64) {
        let Some(w) = &self.window else {
            return (sx, sy);
        };
        let (sw_u, sh_u) = surface_dims(w);
        let sw = sw_u as f64;
        let sh = sh_u as f64;
        let (rw, rh) = if self.viewport.0 > 0 && self.viewport.1 > 0 {
            (self.viewport.0 as f64, self.viewport.1 as f64)
        } else {
            let (dw, dh) = render_dims(w, self.stretch_fill);
            (dw as f64, dh as f64)
        };
        let half_w = sw * 0.5;
        let half_h = sh * 0.5;
        let z = self.zoom_scale.clamp(ZOOM_MIN, ZOOM_MAX);
        // 反向撤销以屏幕中心为锚点的缩放和平移
        let lx = ((sx - half_w - self.pan_x) / z + half_w).clamp(0.0, sw);
        let ly = ((sy - half_h - self.pan_y) / z + half_h).clamp(0.0, sh);
        ((lx / sw) * rw, (ly / sh) * rh)
    }

    /// 将当前 `(zoom_scale, pan_x, pan_y)` 钳位在屏幕边界内并同步到 iOS 子 `CAMetalLayer`。
    fn apply_viewport_transform(&mut self) {
        self.zoom_scale = self.zoom_scale.clamp(ZOOM_MIN, ZOOM_MAX);
        if let Some(w) = &self.window {
            let (sw_u, sh_u) = surface_dims(w);
            let max_pan_x = (self.zoom_scale - 1.0) * (sw_u as f64) * 0.5;
            let max_pan_y = (self.zoom_scale - 1.0) * (sh_u as f64) * 0.5;
            self.pan_x = self.pan_x.clamp(-max_pan_x, max_pan_x);
            self.pan_y = self.pan_y.clamp(-max_pan_y, max_pan_y);
            #[cfg(target_os = "ios")]
            if let Some(vp) = &self.metal_viewport {
                vp.apply_transform(self.zoom_scale, self.pan_x, self.pan_y, w.scale_factor());
            }
        }
    }

    /// 同步 Ruffle 渲染分辨率与 iOS 子 `CAMetalLayer` 布局(旋转/切换全屏铺满时调用)。
    fn sync_viewport(&mut self, force_update: bool) {
        let Some(w) = self.window.clone() else {
            return;
        };
        let screen = surface_dims(&w);
        let (width, height) = render_dims(&w, self.stretch_fill);
        let scale = w.scale_factor();

        if screen != self.screen_px {
            self.screen_px = screen;
            self.apply_viewport_transform();
            #[cfg(target_os = "ios")]
            if let Some(vp) = &self.metal_viewport {
                vp.sync_bounds(&w, self.zoom_scale, self.pan_x, self.pan_y);
            }
        }

        if (force_update || (width, height) != self.viewport) && width > 0 && height > 0 {
            self.viewport = (width, height);
            tracing::info!(
                "viewport 同步 render={}x{} (screen={}x{}, stretch={}) scale={}",
                width,
                height,
                screen.0,
                screen.1,
                self.stretch_fill,
                scale
            );
            self.with_player(|p| {
                p.set_viewport_dimensions(ViewportDimensions {
                    width,
                    height,
                    scale_factor: scale,
                })
            });
            // 仅在外部触发(Resized/手势切换铺满)时请求重绘;RedrawRequested 内紧接着就会 p.render(),
            // 避免在 RedrawRequested 阶段重入 request_redraw 触发 winit iOS 告警。
            if force_update {
                w.request_redraw();
            }
        }
    }

    /// 双指双击:在“原始 960:560 比例(1.0x 居中)”与“全屏铺满拉伸(无黑边)”间一键切换。
    fn toggle_stretch_fill(&mut self) {
        self.stretch_fill = !self.stretch_fill;
        self.zoom_scale = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.apply_viewport_transform();
        self.sync_viewport(true);
        tracing::warn!(
            "画面模式切换: {}",
            if self.stretch_fill {
                "全屏铺满拉伸"
            } else {
                "原始比例 1.0x 居中"
            }
        );
    }

    /// 三指单击:切换调试 HUD 显示/隐藏(默认隐藏以保证 Metal Direct-to-Display 直出省电)。
    #[cfg(target_os = "ios")]
    fn toggle_hud(&mut self) {
        self.hud_visible = !self.hud_visible;
        if let Some(hud) = &self.hud {
            hud.set_visible(self.hud_visible);
        }
        if self.hud_visible {
            let now = Instant::now();
            let since = self.last_mem_check.elapsed().max(Duration::from_millis(100));
            self.last_mem_check = now;
            self.mem_hud_tick(since);
        }
        tracing::warn!("调试 HUD: {}", if self.hud_visible { "显" } else { "隐" });
    }

    /// iOS 热状态采样 + 内存守卫 + 按需刷新调试 HUD。
    /// HUD 默认隐藏时跳过网络状态查询与 UILabel 更新,避免触发 CoreAnimation 合成开销。
    #[cfg(target_os = "ios")]
    fn mem_hud_tick(&mut self, since: Duration) {
        self.cached_thermal = ios_debug_hud::thermal_state_raw();
        let avail = mole::mem::available_mb().unwrap_or(0);

        // 仅在 HUD 可见时计算并更新 UILabel 文本
        if self.hud_visible {
            let foot = mole::mem::footprint_mb().unwrap_or(0);
            let total = mole::mem::total_ram_mb();
            let dframes = self.frames.saturating_sub(self.last_hud_frames);
            self.last_hud_frames = self.frames;
            let fps = if since.as_secs_f64() > 0.0 {
                (dframes as f64 / since.as_secs_f64()).round() as u32
            } else {
                0
            };
            let cap_fps =
                (1000.0 / self.effective_frame_interval(Instant::now()).as_millis().max(1) as f64)
                    .round() as u32;
            let mode = if self.stretch_fill { "铺满" } else { "原比" };
            let temp_str = match self.cached_thermal {
                0 => "正常",
                1 => "偏热",
                2 => "过热",
                3 => "严重",
                _ => "未知",
            };
            if let Some(hud) = &self.hud {
                let text = format!(
                    "FPS {fps}/{cap_fps}  {mode} {z:.1}x\n内存 软件{foot} / 系统{total} MB\n余量 {avail} MB  温度 {temp_str}\n渲染 {api}\n网络 {net}   内核 {rev}",
                    z = self.zoom_scale,
                    api = self.render_api,
                    net = ios_debug_hud::network_status(),
                    rev = RUFFLE_REV,
                );
                hud.set_text(&text);
            }
        } else {
            self.last_hud_frames = self.frames;
        }

        // 自适应内存守卫:延长冷却至 40s(软)/15s(急),避免频繁全量销毁重建 SwapChain 引起发热尖峰
        if avail > 0 {
            let urgent = avail < MEM_URGENT_MB;
            let min_gap = if urgent {
                MEM_TRIM_URGENT_COOLDOWN_SECS
            } else {
                MEM_TRIM_SOFT_COOLDOWN_SECS
            };
            if avail < MEM_SOFT_FLOOR_MB && self.last_pool_trim.elapsed().as_secs() >= min_gap {
                if let Some(w) = self.window.clone() {
                    let (width, height) = render_dims(&w, self.stretch_fill);
                    let scale_factor = w.scale_factor();
                    let foot = mole::mem::footprint_mb().unwrap_or(0);
                    self.with_player(|p| {
                        p.set_viewport_dimensions(ViewportDimensions {
                            width,
                            height,
                            scale_factor,
                        });
                    });
                    self.last_pool_trim = Instant::now();
                    tracing::warn!(
                        "内存守卫{}:余量 {avail}MB → 重置纹理池回收(清前足迹 {foot}MB)",
                        if urgent { "(急)" } else { "" }
                    );
                }
            }
        }
    }

    /// iOS:将原生中文输入弹窗提交的完整字符串逐字注入 Ruffle 并触发回车。
    #[cfg(target_os = "ios")]
    fn flush_ios_text_input(&mut self) {
        if let Some((text, send_enter)) = ios_text_input::take_pending() {
            self.last_input = Instant::now();
            self.with_player(|p| {
                for codepoint in text.chars() {
                    p.handle_event(PlayerEvent::TextInput { codepoint });
                }
                if send_enter {
                    let enter_key = KeyDescriptor {
                        physical_key: PhysicalKey::Enter,
                        logical_key: LogicalKey::Named(RuffleNamedKey::Enter),
                        key_location: KeyLocation::Standard,
                    };
                    p.handle_event(PlayerEvent::KeyDown { key: enter_key });
                    p.handle_event(PlayerEvent::TextControl {
                        code: TextControlCode::Enter,
                    });
                    p.handle_event(PlayerEvent::KeyUp { key: enter_key });
                }
            });
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            tracing::info!("iOS 原生中文输入已注入 ({} 字符)", text.chars().count());
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            // 从后台返回前台:恢复播放与渲染循环
            self.is_suspended = false;
            self.sync_pause_state(el);
            return;
        }
        enter_runtime!(self);
        let attrs = Window::default_attributes().with_title(mole::WINDOW_TITLE);
        #[cfg(not(target_os = "ios"))]
        let attrs = attrs.with_inner_size(LogicalSize::new(mole::STAGE_WIDTH, mole::STAGE_HEIGHT));
        #[cfg(target_os = "ios")]
        let attrs = {
            use winit::platform::ios::{ValidOrientations, WindowAttributesExtIOS};
            attrs
                .with_valid_orientations(ValidOrientations::Landscape)
                .with_prefers_home_indicator_hidden(true)
        };
        let window = Arc::new(el.create_window(attrs).expect("创建窗口失败"));
        let sz = surface_dims(&window);
        tracing::info!(
            "resumed: 窗口 {}x{} scale={}",
            sz.0,
            sz.1,
            window.scale_factor()
        );

        // iOS:先挂载底层子 CAMetalLayer(用于零显存硬件缩放/平移),再创建 wgpu Surface
        #[cfg(target_os = "ios")]
        let metal_viewport = ios_viewport::MetalViewport::new(&window);

        #[cfg(target_os = "ios")]
        let (player, kbd, kbd_gen, render_api) =
            self.build_player(window.clone(), metal_viewport.as_ref());
        #[cfg(not(target_os = "ios"))]
        let (player, kbd, kbd_gen, render_api) = self.build_player(window.clone());

        #[cfg(target_os = "ios")]
        {
            self.render_api = render_api;
        }
        #[cfg(not(target_os = "ios"))]
        let _ = render_api;
        self.viewport = render_dims(&window, self.stretch_fill);
        self.screen_px = sz;
        window.request_redraw();

        // iOS:创建纯触摸复制/粘贴工具条 + 调试 HUD(默认隐藏,三指单击切换),均置于子 CAMetalLayer 之上
        #[cfg(target_os = "ios")]
        {
            self.textbar = ios_textbar::TextBar::new(&window);
            self.hud = ios_debug_hud::DebugHud::new(&window);
            self.metal_viewport = metal_viewport;
        }
        self.window = Some(window);
        self.player = Some(player);
        self.kbd = Some(kbd);
        self.kbd_gen = Some(kbd_gen);
        let now = Instant::now();
        self.last_tick = now;
        self.last_render = now - MIN_FRAME_INTERVAL;
        self.last_input = now;
        self.is_suspended = false;
        self.is_occluded = false;
        self.player_paused = false;

        el.set_control_flow(ControlFlow::WaitUntil(now + MIN_FRAME_INTERVAL));
    }

    fn suspended(&mut self, el: &ActiveEventLoop) {
        self.is_suspended = true;
        self.sync_pause_state(el);
    }

    fn user_event(&mut self, _el: &ActiveEventLoop, event: UserEvent) {
        enter_runtime!(self);
        match event {
            UserEvent::TaskPoll(runnable) => {
                runnable.run();
                // 仅在首帧尚未绘制出来前兜底触发一次重绘;之后严禁在此无条件 request_redraw,
                // 所有重绘统一收口到 about_to_wait 的硬帧率门控,避免 TCP/HTTP 异步包击穿 24 FPS。
                if !self.first_frame_drawn && !self.is_paused() {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            #[cfg(target_os = "ios")]
            UserEvent::TextInputReady => {
                self.flush_ios_text_input();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        enter_runtime!(self);
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Occluded(occluded) => {
                self.is_occluded = occluded;
                self.sync_pause_state(el);
            }
            WindowEvent::Resized(_size) => {
                self.sync_viewport(true);
            }
            WindowEvent::RedrawRequested => {
                if self.is_paused() {
                    return;
                }
                // 布局稳定/旋转后兜底同步渲染尺寸与子 CAMetalLayer bounds
                self.sync_viewport(false);
                self.with_player(|p| p.render());
                self.frames += 1;
                self.first_frame_drawn = true;
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.last_input = Instant::now();
                self.mouse_pos = position;
                let (rx, ry) = self.screen_to_ruffle(position.x, position.y);
                self.with_player(|p| p.handle_event(PlayerEvent::MouseMove { x: rx, y: ry }));
            }
            WindowEvent::CursorLeft { .. } => {
                self.with_player(|p| p.handle_event(PlayerEvent::MouseLeave));
            }
            // ★ 多点触控(iOS):
            //   - 单指点击/拖动:按当前 zoom/pan/拉伸状态反向换算坐标(Moved 按 25ms 节流);
            //   - 双指捏合/拖动:平滑缩放(1.0~3.0x)并围绕双指中心平移;
            //   - 双指双击:在“原始比例 1.0x 居中”与“全屏铺满拉伸”间切换;
            //   - 三指单击:切换调试 HUD 显示/隐藏。
            WindowEvent::Touch(Touch {
                id,
                phase,
                location,
                ..
            }) => {
                let now = Instant::now();
                self.last_input = now;
                let (x, y) = (location.x, location.y);
                self.mouse_pos = location;

                // iOS:单指点中纯触摸文本工具条(复制/剪切/全选)时优先响应并吞掉事件
                #[cfg(target_os = "ios")]
                if !self.gestures.in_multi && self.gestures.active.len() <= 1 {
                    if let Some(tb) = &self.textbar {
                        if let Some(action) = tb.hit_test(x, y) {
                            if phase == TouchPhase::Started {
                                let (code, name) = match action {
                                    ios_textbar::TextAction::Copy => (TextControlCode::Copy, "复制"),
                                    ios_textbar::TextAction::Cut => (TextControlCode::Cut, "剪切"),
                                    ios_textbar::TextAction::SelectAll => {
                                        (TextControlCode::SelectAll, "全选")
                                    }
                                };
                                self.with_player(|p| {
                                    p.handle_event(PlayerEvent::TextControl { code })
                                });
                                tracing::info!("文本工具条:{name}");
                            }
                            return;
                        }
                    }
                }

                match phase {
                    TouchPhase::Started => {
                        if self.gestures.active.is_empty() {
                            self.gestures.reset_sequence();
                            self.gestures.gesture_start = Some(now);
                        }
                        self.gestures.upsert(id, x, y);
                        let count = self.gestures.active.len();
                        self.gestures.max_fingers = self.gestures.max_fingers.max(count);

                        if count == 1 && !self.gestures.in_multi {
                            let (rx, ry) = self.screen_to_ruffle(x, y);
                            self.gestures.single_down = true;
                            self.gestures.last_move_sent = now;
                            self.with_player(|p| {
                                p.handle_event(PlayerEvent::MouseMove { x: rx, y: ry });
                                p.handle_event(PlayerEvent::MouseDown {
                                    x: rx,
                                    y: ry,
                                    button: RuffleButton::Left,
                                    index: None,
                                });
                            });
                        } else if count >= 2 {
                            self.gestures.in_multi = true;
                            // 若此前已发过单指按下,移到舞台外释放避免误触发点击或按钮卡住
                            if self.gestures.single_down {
                                self.gestures.single_down = false;
                                self.with_player(|p| {
                                    p.handle_event(PlayerEvent::MouseUp {
                                        x: -1000.0,
                                        y: -1000.0,
                                        button: RuffleButton::Left,
                                    });
                                    p.handle_event(PlayerEvent::MouseLeave);
                                });
                            }
                            if count == 2 {
                                if let Some((dist, mid)) = self.gestures.two_finger_metrics() {
                                    self.gestures.two_finger_start_dist = dist;
                                    self.gestures.two_finger_start_mid = mid;
                                    self.gestures.prev_pinch_dist = dist;
                                    self.gestures.prev_pinch_mid = mid;
                                    self.gestures.two_finger_moved = false;
                                }
                            } else if count == 3 {
                                self.gestures.three_finger_anchor = self.gestures.centroid();
                                self.gestures.three_finger_moved = false;
                            }
                        }
                    }
                    TouchPhase::Moved => {
                        self.gestures.upsert(id, x, y);
                        let count = self.gestures.active.len();
                        if !self.gestures.in_multi && count == 1 {
                            // 节流单指滑动(25ms 合并一次),降低 120Hz 触摸导致的无谓唤醒
                            if now.duration_since(self.gestures.last_move_sent)
                                >= TOUCH_MOVE_INTERVAL
                            {
                                self.gestures.last_move_sent = now;
                                let (rx, ry) = self.screen_to_ruffle(x, y);
                                self.with_player(|p| {
                                    p.handle_event(PlayerEvent::MouseMove { x: rx, y: ry })
                                });
                            }
                        } else if count == 2 && self.gestures.max_fingers == 2 {
                            if let Some((dist, mid)) = self.gestures.two_finger_metrics() {
                                let start_mid = self.gestures.two_finger_start_mid;
                                if (dist - self.gestures.two_finger_start_dist).abs() > 14.0
                                    || (mid.0 - start_mid.0).hypot(mid.1 - start_mid.1) > 14.0
                                {
                                    self.gestures.two_finger_moved = true;
                                }
                                if self.gestures.prev_pinch_dist > 10.0 && dist > 10.0 {
                                    let (sw_u, sh_u) = self
                                        .window
                                        .as_ref()
                                        .map(|w| surface_dims(w))
                                        .unwrap_or((1, 1));
                                    let half_w = sw_u as f64 * 0.5;
                                    let half_h = sh_u as f64 * 0.5;

                                    let z_old = self.zoom_scale.clamp(ZOOM_MIN, ZOOM_MAX);
                                    let z_new = (z_old * (dist / self.gestures.prev_pinch_dist))
                                        .clamp(ZOOM_MIN, ZOOM_MAX);
                                    let (prev_mx, prev_my) = self.gestures.prev_pinch_mid;
                                    // 围绕双指中点平滑缩放 + 同步跟随双指平移
                                    let lx = (prev_mx - half_w - self.pan_x) / z_old + half_w;
                                    let ly = (prev_my - half_h - self.pan_y) / z_old + half_h;
                                    self.zoom_scale = z_new;
                                    self.pan_x = (mid.0 - half_w) - z_new * (lx - half_w);
                                    self.pan_y = (mid.1 - half_h) - z_new * (ly - half_h);
                                    self.apply_viewport_transform();
                                }
                                self.gestures.prev_pinch_dist = dist;
                                self.gestures.prev_pinch_mid = mid;
                            }
                        } else if count >= 3 {
                            let c = self.gestures.centroid();
                            let a = self.gestures.three_finger_anchor;
                            if (c.0 - a.0).hypot(c.1 - a.1) > 24.0 {
                                self.gestures.three_finger_moved = true;
                            }
                        }
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        self.gestures.remove(id);
                        if !self.gestures.in_multi {
                            let (rx, ry) = self.screen_to_ruffle(x, y);
                            self.gestures.single_down = false;
                            self.with_player(|p| {
                                p.handle_event(PlayerEvent::MouseMove { x: rx, y: ry });
                                p.handle_event(PlayerEvent::MouseUp {
                                    x: rx,
                                    y: ry,
                                    button: RuffleButton::Left,
                                });
                                p.handle_event(PlayerEvent::MouseLeave);
                            });
                        }

                        if self.gestures.active.is_empty() {
                            let elapsed = self
                                .gestures
                                .gesture_start
                                .map(|t| now.duration_since(t))
                                .unwrap_or(Duration::MAX);
                            let max_f = self.gestures.max_fingers;
                            let two_moved = self.gestures.two_finger_moved;
                            let three_moved = self.gestures.three_finger_moved;

                            if max_f == 3 && !three_moved && elapsed < Duration::from_millis(450) {
                                #[cfg(target_os = "ios")]
                                self.toggle_hud();
                            } else if max_f == 2
                                && !two_moved
                                && elapsed < Duration::from_millis(350)
                            {
                                let is_double = self
                                    .gestures
                                    .last_two_finger_tap
                                    .map(|t| now.duration_since(t) < Duration::from_millis(450))
                                    .unwrap_or(false);
                                if is_double {
                                    self.gestures.last_two_finger_tap = None;
                                    self.toggle_stretch_fill();
                                } else {
                                    self.gestures.last_two_finger_tap = Some(now);
                                }
                            }
                            self.gestures.reset_sequence();
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.last_input = Instant::now();
                let btn = match button {
                    MouseButton::Left => RuffleButton::Left,
                    MouseButton::Right => RuffleButton::Right,
                    MouseButton::Middle => RuffleButton::Middle,
                    _ => RuffleButton::Unknown,
                };
                let (x, y) = self.screen_to_ruffle(self.mouse_pos.x, self.mouse_pos.y);
                let ev = match state {
                    ElementState::Pressed => PlayerEvent::MouseDown {
                        x,
                        y,
                        button: btn,
                        index: None,
                    },
                    ElementState::Released => PlayerEvent::MouseUp { x, y, button: btn },
                };
                self.with_player(|p| p.handle_event(ev));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.last_input = Instant::now();
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => p.y / 100.0,
                };
                self.with_player(|p| {
                    p.handle_event(PlayerEvent::MouseWheel {
                        delta: MouseWheelDelta::Lines(lines),
                    })
                });
            }
            WindowEvent::ModifiersChanged(new) => {
                self.modifiers = new;
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.last_input = Instant::now();
                let key = keymap::winit_input_to_ruffle_key_descriptor(&event);
                let modifiers = self.modifiers;
                self.with_player(|p| match event.state {
                    ElementState::Pressed => {
                        p.handle_event(PlayerEvent::KeyDown { key });
                        if let Some(code) = keymap::winit_to_ruffle_text_control(&event, modifiers)
                        {
                            p.handle_event(PlayerEvent::TextControl { code });
                        } else if let Some(text) = &event.text {
                            for codepoint in text.chars() {
                                p.handle_event(PlayerEvent::TextInput { codepoint });
                            }
                        }
                    }
                    ElementState::Released => {
                        p.handle_event(PlayerEvent::KeyUp { key });
                    }
                });
            }
            WindowEvent::Ime(ime) => {
                self.last_input = Instant::now();
                self.with_player(|p| match ime {
                    Ime::Preedit(text, cursor) => {
                        p.handle_event(PlayerEvent::Ime(ImeEvent::Preedit(text, cursor)));
                    }
                    Ime::Commit(text) => {
                        p.handle_event(PlayerEvent::Ime(ImeEvent::Commit(text)));
                    }
                    Ime::Enabled | Ime::Disabled => {}
                });
            }
            _ => {}
        }
    }

    // 硬限帧 + 挂机降帧 + 温控降频驱动循环:渲染严格收口在 RedrawRequested
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.is_paused() {
            el.set_control_flow(ControlFlow::Wait);
            return;
        }
        enter_runtime!(self);

        // iOS:优先注入原生中文输入弹窗确认的文字
        #[cfg(target_os = "ios")]
        self.flush_ios_text_input();

        // 软键盘 / iOS 原生中文输入弹窗 + 文本工具条按需开关
        if let Some(kbd) = &self.kbd {
            let want = kbd.load(Ordering::Relaxed);
            let cur_kbd_gen = self
                .kbd_gen
                .as_ref()
                .map(|g| g.load(Ordering::Relaxed))
                .unwrap_or(0);
            let state_changed = want != self.kbd_on;
            let reopened = want && cur_kbd_gen != self.last_kbd_gen;

            if state_changed || reopened {
                self.kbd_on = want;
                self.last_kbd_gen = cur_kbd_gen;

                // 桌面端继续用 winit IME;iOS 端由原生 UIAlertController+UITextField 接管,
                // 不再调用 set_ime_allowed(true) 避免与原生输入框抢焦点、解决横屏拼音无法选字问题。
                #[cfg(not(target_os = "ios"))]
                if state_changed {
                    if let Some(w) = &self.window {
                        w.set_ime_allowed(want);
                    }
                    tracing::info!("软键盘 {}", if want { "开" } else { "关" });
                }

                #[cfg(target_os = "ios")]
                {
                    if state_changed {
                        if let (Some(tb), Some(w)) = (self.textbar.as_mut(), self.window.as_ref()) {
                            if want {
                                let scale = w.scale_factor();
                                let (w_px, _) = surface_dims(w);
                                tb.layout(w_px as f64 / scale, scale);
                            }
                            tb.set_visible(want);
                        }
                        if !want {
                            mole::paste_bridge::clear();
                        }
                    }
                    if want && !ios_text_input::is_open() {
                        if let Some(w) = &self.window {
                            ios_text_input::present(w);
                        }
                    }
                }
            }
        }

        // iOS:UIPasteControl 授权投递后,这里发一次 TextControl::Paste 让 Ruffle 取 clipboard_content
        #[cfg(target_os = "ios")]
        if mole::paste_bridge::take_pending() {
            self.last_input = Instant::now();
            self.with_player(|p| {
                p.handle_event(PlayerEvent::TextControl {
                    code: TextControlCode::Paste,
                })
            });
            tracing::info!("UIPasteControl→粘贴已注入");
        }

        // 引擎逻辑 tick + 硬性渲染帧间隔门控(24 FPS 基础 + 挂机 12/5 FPS + 温控 20/12 FPS)
        let now = Instant::now();
        let dt_ms = now.duration_since(self.last_tick).as_secs_f64() * 1000.0;
        self.last_tick = now;

        let target_interval = self.effective_frame_interval(now);
        let (needs_render, til) = self
            .with_player(|p| {
                p.tick(FloatDuration::from_millis(dt_ms));
                (p.needs_render(), p.time_til_next_frame())
            })
            .unwrap_or((false, target_interval));

        let since_render = now.duration_since(self.last_render);
        let mut wait_dur = til.max(MIN_WAIT_FLOOR);

        if needs_render {
            if since_render >= target_interval {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
                self.last_render = now;
            } else {
                // 未到下一渲染时间窗:精准睡到时间窗边界,杜绝高频无效重绘
                let rem = target_interval - since_render;
                wait_dur = wait_dur.min(rem).max(MIN_WAIT_FLOOR);
            }
        } else if target_interval > MIN_FRAME_INTERVAL {
            wait_dur = wait_dur.max(target_interval.min(Duration::from_millis(100)));
        }

        // iOS 热状态采样 + 内存守卫 + (仅可见时)刷新 HUD:隐藏时降为每 1.5s 评估一次
        #[cfg(target_os = "ios")]
        {
            let check_ms: u128 = if self.hud_visible { 1000 } else { 1500 };
            let since = self.last_mem_check.elapsed();
            if since.as_millis() >= check_ms {
                self.last_mem_check = now;
                self.mem_hud_tick(since);
            }
        }

        el.set_control_flow(ControlFlow::WaitUntil(now + wait_dur));
    }
}

fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // iOS Release 关闭 avm_trace=info / ruffle=info 刷屏日志,避免主线程持续格式化与系统日志 I/O
        #[cfg(all(target_os = "ios", not(debug_assertions)))]
        let spec = "error,moleruffle=warn";
        #[cfg(not(all(target_os = "ios", not(debug_assertions))))]
        let spec = "warn,winit=error,ruffle=info,avm_trace=info,moleruffle=info";
        tracing_subscriber::EnvFilter::new(spec)
    });
    tracing_subscriber::fmt().with_env_filter(filter).init();

    tracing::info!("MoleRuffle 启动,加载 {}", mole::GAME_SWF_URL);

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy)?;
    event_loop.run_app(&mut app)?;
    Ok(())
}
