//! iOS 硬件加速视口层:独立子 `CAMetalLayer`,支持零显存开销的双指捏合缩放(1.0~3.0x)与平移。
//!
//! 为什么用子 `CAMetalLayer` 而不是直接 transform `winit` 的根 `UIView`:
//!   1. `winit` 通过根 `UIView` 的 `frame`/`bounds` 计算 `outer_size()` 与 `Touch.location`,
//!      直接改根 view 的 `transform` 会让 `frame` 放大 3 倍 → 误触发 `Resized` 与触摸坐标错乱。
//!   2. 根 `UIView` 上挂有 `DebugHud` 与 `TextBar` 原生子视图,它们不应随画面缩放平移移出屏幕。
//!   3. 给根 `UIView` 挂一个位于最底层(index 0)的子 `CAMetalLayer`,并让 `wgpu` 通过
//!      `SurfaceTargetUnsafe::CoreAnimationLayer` 直接往它渲染:
//!      - 缩放=1.0 时 `affineTransform` 为单位矩阵,零额外显存/渲染 Pass;
//!      - 双指缩放/平移时仅通过 `CATransaction(disableActions=true)` 更新 `CAMetalLayer` 的
//!        `CGAffineTransform`,由 Apple CoreAnimation 硬件实时合成,顺滑且不增加 Ruffle 渲染负载;
//!      - 根 `UIView` 开启 `clipsToBounds = true`,放大后的溢出边缘自动裁剪;
//!      - 根 `UIView` 的 `frame`、`outer_size`、`Touch.location` 以及 HUD/TextBar 均完全不受影响。

use std::ffi::c_void;

use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send, msg_send_id};
use objc2_foundation::{CGPoint, CGRect, CGSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

/// 对应 Apple 64 位 `<CoreFoundation/CFCGAffineTransform.h>` 的 `CGAffineTransform`。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGAffineTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

impl CGAffineTransform {
    fn scale_translate(scale: f64, tx_pt: f64, ty_pt: f64) -> Self {
        Self {
            a: scale,
            b: 0.0,
            c: 0.0,
            d: scale,
            tx: tx_pt,
            ty: ty_pt,
        }
    }
}

// SAFETY: 布局与 64 位 iOS Objective-C `{CGAffineTransform=dddddd}` 完全一致。
unsafe impl Encode for CGAffineTransform {
    const ENCODING: Encoding = Encoding::Struct(
        "CGAffineTransform",
        &[
            Encoding::Double,
            Encoding::Double,
            Encoding::Double,
            Encoding::Double,
            Encoding::Double,
            Encoding::Double,
        ],
    );
}

/// 持有 wgpu 渲染目标所绑定的独立子 `CAMetalLayer`。
///
/// 生命周期约束:必须在 `wgpu::Surface`(即 `Player`) **之后** Drop,
/// 调用方应确保 `App` 结构体字段中 `player` 声明在 `metal_viewport` 之前。
pub struct MetalViewport {
    layer: Retained<AnyObject>,
}

impl MetalViewport {
    /// 在 winit 的 `UIView` 根层底部创建并挂载一个 `CAMetalLayer`。必须在主线程调用。
    pub fn new(window: &Window) -> Option<Self> {
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::UiKit(h) = handle.as_raw() else {
            return None;
        };
        let ui_view = h.ui_view.as_ptr() as *mut AnyObject;
        if ui_view.is_null() {
            return None;
        }

        let layer: Retained<AnyObject> = unsafe {
            // 放大时裁剪溢出屏幕边界的内容
            let _: () = msg_send![ui_view, setClipsToBounds: Bool::YES];

            let root_layer: *mut AnyObject = msg_send![ui_view, layer];
            if root_layer.is_null() {
                return None;
            }
            let bounds: CGRect = msg_send![ui_view, bounds];
            let scale = window.scale_factor();

            let metal_layer: Option<Retained<AnyObject>> = msg_send_id![class!(CAMetalLayer), new];
            let metal_layer = metal_layer?;
            let _: () = msg_send![&*metal_layer, setOpaque: Bool::YES];
            let _: () = msg_send![&*metal_layer, setContentsScale: scale];
            let _: () = msg_send![&*metal_layer, setBounds: bounds];
            let center = CGPoint {
                x: bounds.origin.x + bounds.size.width * 0.5,
                y: bounds.origin.y + bounds.size.height * 0.5,
            };
            let _: () = msg_send![&*metal_layer, setPosition: center];
            // 插到 index 0(位于后续添加的 TextBar / DebugHud subview 图层之下)
            let _: () = msg_send![root_layer, insertSublayer: &*metal_layer atIndex: 0u32];
            metal_layer
        };

        Some(Self { layer })
    }

    /// 提供给 `wgpu::SurfaceTargetUnsafe::CoreAnimationLayer` 的原始 `CAMetalLayer*`。
    pub fn raw_layer_ptr(&self) -> *mut c_void {
        (&*self.layer as *const AnyObject) as *mut c_void
    }

    /// 窗口布局稳定/旋转后同步 `CAMetalLayer` 的 `bounds`/`position`/`contentsScale`。
    /// 传入当前缩放/平移参数以便同步时保持变换一致。
    pub fn sync_bounds(
        &self,
        window: &Window,
        zoom: f64,
        pan_x_px: f64,
        pan_y_px: f64,
    ) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::UiKit(h) = handle.as_raw() else {
            return;
        };
        let ui_view = h.ui_view.as_ptr() as *mut AnyObject;
        if ui_view.is_null() {
            return;
        }
        let scale = window.scale_factor().max(1.0);
        unsafe {
            let bounds: CGRect = msg_send![ui_view, bounds];
            let center = CGPoint {
                x: bounds.origin.x + bounds.size.width * 0.5,
                y: bounds.origin.y + bounds.size.height * 0.5,
            };
            let tf = CGAffineTransform::scale_translate(
                zoom,
                pan_x_px / scale,
                pan_y_px / scale,
            );
            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction), setDisableActions: Bool::YES];
            let _: () = msg_send![&*self.layer, setContentsScale: scale];
            let _: () = msg_send![
                &*self.layer,
                setBounds: CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize {
                        width: bounds.size.width,
                        height: bounds.size.height,
                    },
                }
            ];
            let _: () = msg_send![&*self.layer, setPosition: center];
            let _: () = msg_send![&*self.layer, setAffineTransform: tf];
            let _: () = msg_send![class!(CATransaction), commit];
        }
    }

    /// 实时更新缩放(1.0~3.0x)与平移(物理像素 → 自动除以 scale_factor 转为逻辑点)。
    /// 包在 `CATransaction(disableActions=true)` 中,消除 CoreAnimation 默认 0.25s 隐式动画延迟。
    pub fn apply_transform(&self, zoom: f64, pan_x_px: f64, pan_y_px: f64, scale_factor: f64) {
        let sf = scale_factor.max(1.0);
        let tf = CGAffineTransform::scale_translate(zoom, pan_x_px / sf, pan_y_px / sf);
        unsafe {
            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction), setDisableActions: Bool::YES];
            let _: () = msg_send![&*self.layer, setAffineTransform: tf];
            let _: () = msg_send![class!(CATransaction), commit];
        }
    }
}

impl Drop for MetalViewport {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![&*self.layer, removeFromSuperlayer];
        }
    }
}
