//! iOS 原生中文拼音输入桥接(`UIAlertController` + `UITextField`)。
//!
//! 根因:winit iOS 的 `WinitView` 仅实现最小化 `UIKeyInput`,未实现 `UITextInput` 协议
//! (`markedTextRange` / `selectedTextRange`),导致横屏模式下 iOS 系统中文拼音候选栏无法正常选字。
//!
//! 方案:当 Flash 文本框聚焦/请求键盘时,用 Objective-C Runtime 弹出原生 `UIAlertController`
//! (内嵌系统原生 `UITextField` 与“发送/确定”“取消”按钮),借用 UIKit 完整 IME 管线正常显示
//! 横屏拼音候选栏与联想词;用户选字确认后,将完整 UTF-8 字符串经静态缓冲 + `EventLoopProxy`
//! 唤醒主事件循环,逐字注入 Ruffle `PlayerEvent::TextInput` 并触发回车。

use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use block2::RcBlock;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use crate::UserEvent;

/// 弹窗是否正在显示(防止主循环重复弹出)。
static DIALOG_OPEN: AtomicBool = AtomicBool::new(false);

/// 当前弹出 `UIAlertController` 内嵌的 `UITextField*`(仅弹窗存活期间有效,主线程读写,零循环引用)。
static ACTIVE_TEXTFIELD: Mutex<usize> = Mutex::new(0);

/// 待注入 Ruffle 的文本队列:(完整字符串, 是否附带发送回车)。
static PENDING_SUBMIT: Mutex<Option<(String, bool)>> = Mutex::new(None);

/// 用于弹窗点确定后立即唤醒休眠在 `WaitUntil` 中的 winit 主循环。
static WAKE_PROXY: Mutex<Option<EventLoopProxy<UserEvent>>> = Mutex::new(None);

/// 注册事件循环唤醒代理(在 App 启动时调用一次)。
pub fn set_wake_proxy(proxy: EventLoopProxy<UserEvent>) {
    if let Ok(mut g) = WAKE_PROXY.lock() {
        *g = Some(proxy);
    }
}

/// 当前原生输入弹窗是否打开。
pub fn is_open() -> bool {
    DIALOG_OPEN.load(Ordering::Acquire)
}

/// 取出待注入 Ruffle 的输入结果(消费一次)。
pub fn take_pending() -> Option<(String, bool)> {
    PENDING_SUBMIT.lock().ok().and_then(|mut g| g.take())
}

/// 在当前最顶层 `UIViewController` 上弹出原生中文输入弹窗。必须在主线程调用。
pub fn present(window: &Window) {
    if DIALOG_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let Ok(handle) = window.window_handle() else {
        DIALOG_OPEN.store(false, Ordering::Release);
        return;
    };
    let RawWindowHandle::UiKit(h) = handle.as_raw() else {
        DIALOG_OPEN.store(false, Ordering::Release);
        return;
    };
    let ui_view = h.ui_view.as_ptr() as *mut AnyObject;
    if ui_view.is_null() {
        DIALOG_OPEN.store(false, Ordering::Release);
        return;
    }

    unsafe {
        let ui_window: *mut AnyObject = msg_send![ui_view, window];
        if ui_window.is_null() {
            DIALOG_OPEN.store(false, Ordering::Release);
            return;
        }
        let mut vc: *mut AnyObject = msg_send![ui_window, rootViewController];
        if vc.is_null() {
            DIALOG_OPEN.store(false, Ordering::Release);
            return;
        }
        // 找到最顶层正在展示的 UIViewController
        loop {
            let presented: *mut AnyObject = msg_send![vc, presentedViewController];
            if presented.is_null() {
                break;
            }
            vc = presented;
        }

        // UIAlertControllerStyleAlert = 1
        let title = NSString::from_str("文字输入");
        let alert: *mut AnyObject = msg_send![
            class!(UIAlertController),
            alertControllerWithTitle: &*title
            message: ptr::null::<AnyObject>()
            preferredStyle: 1isize
        ];
        if alert.is_null() {
            DIALOG_OPEN.store(false, Ordering::Release);
            return;
        }

        // 1) 内嵌原生 UITextField(完整支持 iOS 横屏中文拼音候选栏/剪贴板粘贴/清除按钮)
        let cfg_block = RcBlock::new(move |tf: *mut AnyObject| {
            if !tf.is_null() {
                let ph = NSString::from_str("支持中文拼音输入，点确定发送");
                unsafe {
                    let _: () = msg_send![tf, setPlaceholder: &*ph];
                    // UITextFieldViewModeWhileEditing = 1
                    let _: () = msg_send![tf, setClearButtonMode: 1isize];
                    // UIReturnKeyDone = 9
                    let _: () = msg_send![tf, setReturnKeyType: 9isize];
                }
                if let Ok(mut g) = ACTIVE_TEXTFIELD.lock() {
                    *g = tf as usize;
                }
            }
        });
        let _: () = msg_send![alert, addTextFieldWithConfigurationHandler: &*cfg_block];

        // 2) 取消按钮(UIAlertActionStyleCancel = 1)
        let cancel_title = NSString::from_str("取消");
        let cancel_block = RcBlock::new(move |_action: *mut AnyObject| {
            if let Ok(mut g) = ACTIVE_TEXTFIELD.lock() {
                *g = 0;
            }
            DIALOG_OPEN.store(false, Ordering::Release);
        });
        let cancel_action: *mut AnyObject = msg_send![
            class!(UIAlertAction),
            actionWithTitle: &*cancel_title
            style: 1isize
            handler: &*cancel_block
        ];
        let _: () = msg_send![alert, addAction: cancel_action];

        // 3) 发送/确定按钮(UIAlertActionStyleDefault = 0,设为 preferredAction)
        let ok_title = NSString::from_str("发送 / 确定");
        let ok_block = RcBlock::new(move |_action: *mut AnyObject| {
            let tf_addr = ACTIVE_TEXTFIELD
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or(0);
            DIALOG_OPEN.store(false, Ordering::Release);

            if tf_addr != 0 {
                let tf = tf_addr as *mut AnyObject;
                let text_opt = unsafe {
                    let ns_text: *mut AnyObject = msg_send![tf, text];
                    if ns_text.is_null() {
                        None
                    } else {
                        let cstr: *const c_char = msg_send![ns_text, UTF8String];
                        if cstr.is_null() {
                            None
                        } else {
                            Some(CStr::from_ptr(cstr).to_string_lossy().into_owned())
                        }
                    }
                };
                if let Some(text) = text_opt {
                    if !text.is_empty() {
                        if let Ok(mut q) = PENDING_SUBMIT.lock() {
                            *q = Some((text, true));
                        }
                        if let Ok(g) = WAKE_PROXY.lock() {
                            if let Some(proxy) = g.as_ref() {
                                let _ = proxy.send_event(UserEvent::TextInputReady);
                            }
                        }
                    }
                }
            }
        });
        let ok_action: *mut AnyObject = msg_send![
            class!(UIAlertAction),
            actionWithTitle: &*ok_title
            style: 0isize
            handler: &*ok_block
        ];
        let _: () = msg_send![alert, addAction: ok_action];
        let _: () = msg_send![alert, setPreferredAction: ok_action];

        // 4) 展示弹窗(传空 block 避免 completion 的 @? 类型编码不匹配)
        let completion = RcBlock::new(|| {});
        let _: () = msg_send![
            vc,
            presentViewController: alert
            animated: objc2::runtime::Bool::YES
            completion: &*completion
        ];
    }
}
