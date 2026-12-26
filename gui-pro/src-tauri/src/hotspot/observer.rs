//! Listens for adapter changes, so that a hotspot turned on in Windows is seen (D-09).
//!
//! Two registrations with IP Helper: interface changes and unicast address changes. Their callbacks
//! run on a Windows worker thread and only ask the worker for a look: an event is a reason to read,
//! never a verdict. The app's connection monitor has registrations of its own.

use std::sync::Arc;

use super::Shared;

/// The two registrations. Dropping it cancels both before their contexts are freed.
pub(super) struct Observer {
    _interface: Option<imp::Registration>,
    _address: Option<imp::Registration>,
}

/// A registration that Windows refuses is left out: the glance at every connect still looks.
pub(super) fn watch(shared: &Arc<Shared>) -> Observer {
    Observer {
        _interface: imp::register_interface(shared),
        _address: imp::register_address(shared),
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
        MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    use super::super::Shared;

    /// One registration and the context it hands the OS: a `Box<Arc<Shared>>` leaked to a raw
    /// pointer. The OS may call back from any worker thread until the registration is cancelled.
    pub(super) struct Registration {
        handle: HANDLE,
        ctx: *mut Arc<Shared>,
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            // SAFETY: `handle` is a live registration made by `register`. Cancelling first means
            // the OS has no callback running and starts none after this returns, so only then is
            // the context freed, exactly once. The cancel waits for a running callback, so it must
            // never be made from one: a registration is dropped by the worker thread only.
            unsafe {
                CancelMibChangeNotify2(self.handle);
                drop(Box::from_raw(self.ctx));
            }
        }
    }

    /// Registers one notification kind. A status other than 0 frees the box at once, because the OS
    /// keeps nothing.
    fn register(
        shared: &Arc<Shared>,
        start: impl FnOnce(*const c_void, &mut HANDLE) -> u32,
    ) -> Option<Registration> {
        let ctx: *mut Arc<Shared> = Box::into_raw(Box::new(Arc::clone(shared)));
        let mut handle: HANDLE = std::ptr::null_mut();
        let status = start(ctx as *const c_void, &mut handle);
        if status != 0 {
            // SAFETY: the registration failed, so the OS never stored `ctx`; this is its only owner
            // and it is reclaimed exactly once.
            unsafe { drop(Box::from_raw(ctx)) };
            return None;
        }
        Some(Registration { handle, ctx })
    }

    pub(super) fn register_interface(shared: &Arc<Shared>) -> Option<Registration> {
        register(shared, |ctx, handle| {
            // SAFETY: `ctx` stays valid until `Registration::drop` frees it after the cancel. Both
            // families, and no synthetic first callback: only real changes are wanted.
            unsafe { NotifyIpInterfaceChange(AF_UNSPEC, Some(interface_changed), ctx, 0, handle) }
        })
    }

    pub(super) fn register_address(shared: &Arc<Shared>) -> Option<Registration> {
        register(shared, |ctx, handle| {
            // SAFETY: as above.
            unsafe {
                NotifyUnicastIpAddressChange(AF_UNSPEC, Some(address_changed), ctx, 0, handle)
            }
        })
    }

    pub(super) unsafe extern "system" fn interface_changed(
        ctx: *const c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        _kind: MIB_NOTIFICATION_TYPE,
    ) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` is the `Box<Arc<Shared>>` of the registration, which outlives every
        // callback because it is freed only after the cancel. It is only borrowed here.
        let shared = unsafe { &*(ctx as *const Arc<Shared>) };
        shared.ask_look();
    }

    pub(super) unsafe extern "system" fn address_changed(
        ctx: *const c_void,
        _row: *const MIB_UNICASTIPADDRESS_ROW,
        _kind: MIB_NOTIFICATION_TYPE,
    ) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: as in `interface_changed`.
        let shared = unsafe { &*(ctx as *const Arc<Shared>) };
        shared.ask_look();
    }
}

/// Without Windows there is nothing to register.
#[cfg(not(windows))]
mod imp {
    use std::sync::Arc;

    use super::super::Shared;

    pub(super) struct Registration;

    pub(super) fn register_interface(_shared: &Arc<Shared>) -> Option<Registration> {
        None
    }

    pub(super) fn register_address(_shared: &Arc<Shared>) -> Option<Registration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotspot::Msg;

    #[test]
    fn register_and_drop_frees_the_context() {
        let (shared, _receiver) = Shared::new();
        let observer = watch(&shared);
        #[cfg(windows)]
        assert!(
            observer._interface.is_some() && observer._address.is_some(),
            "Windows takes both, so there are two contexts to free"
        );
        drop(observer);
        assert_eq!(
            Arc::strong_count(&shared),
            1,
            "the boxed contexts must be freed on drop (no leak)"
        );
    }

    /// The `Arc` count cannot see the order inside `Drop`: with the cancel removed, or put after the
    /// free, Windows could call back into freed memory and the count would still be 1.
    #[test]
    fn the_cancel_stands_before_the_context_is_freed() {
        let source = include_str!("observer.rs").replace("\r\n", "\n");
        let production = source
            .split("#[cfg(test)]\nmod ")
            .next()
            .unwrap_or_default();
        let body = production
            .split("impl Drop for Registration {")
            .nth(1)
            .and_then(|tail| tail.split("\n    }\n").next())
            .expect("the Drop of a registration");
        let code: String = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let cancel = code
            .find("CancelMibChangeNotify2(self.handle)")
            .expect("Drop cancels the registration");
        let free = code
            .find("Box::from_raw(self.ctx)")
            .expect("Drop frees the context");
        assert!(cancel < free, "the context is freed before the cancel");
    }

    #[cfg(windows)]
    #[test]
    fn a_callback_asks_for_a_look_and_ignores_null() {
        let (shared, receiver) = Shared::new();
        let looks = || {
            receiver
                .try_iter()
                .filter(|msg| matches!(msg, Msg::Look))
                .count()
        };
        let ctx = Box::into_raw(Box::new(Arc::clone(&shared)));
        let ptr = ctx as *const core::ffi::c_void;
        // SAFETY: `ptr` is a live boxed `Arc<Shared>`, freed below after the calls. The row
        // pointers are null because the callbacks never read them.
        unsafe {
            imp::interface_changed(std::ptr::null(), std::ptr::null(), 0);
            imp::address_changed(std::ptr::null(), std::ptr::null(), 0);
            assert_eq!(looks(), 0, "a null context does nothing");
            imp::interface_changed(ptr, std::ptr::null(), 0);
            imp::address_changed(ptr, std::ptr::null(), 1);
            assert_eq!(looks(), 1, "one message until the look is taken");
            shared.take_look();
            imp::address_changed(ptr, std::ptr::null(), 0);
            assert_eq!(looks(), 1);
            drop(Box::from_raw(ctx));
        }
        assert_eq!(Arc::strong_count(&shared), 1);
    }
}
