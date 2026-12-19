use super::{Action, CONFIRM_LABEL, OPEN_LABEL, STOP_LABEL, icon};
use anyhow::{Context, Result};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{NSObject, NSObjectProtocol},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBitmapFormat, NSBitmapImageRep,
    NSDeviceRGBColorSpace, NSEventMask, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSSize, NSString, ns_string};
use std::{cell::Cell, ptr};

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PsessTrayTarget"]
    #[ivars = Cell<Option<Action>>]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(openApp:))]
        fn open(&self, _: &NSMenuItem) {
            self.ivars().set(Some(Action::Open));
        }

        #[unsafe(method(stopDaemon:))]
        fn stop(&self, _: &NSMenuItem) {
            self.ivars().set(Some(Action::Stop));
        }

        #[unsafe(method(confirmStop:))]
        fn confirm(&self, _: &NSMenuItem) {
            self.ivars().set(Some(Action::Confirm));
        }
    }
);

fn template_image() -> Result<Retained<NSImage>> {
    let (width, height, rgba) = icon()?;
    // Null planes ask AppKit to own the tightly packed, straight-alpha RGBA buffer.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), ptr::null_mut(), width as isize, height as isize,
            8, 4, true, false, NSDeviceRGBColorSpace, NSBitmapFormat::AlphaNonpremultiplied,
            width as isize * 4, 32,
        )
    }.context("Cannot allocate the tray bitmap")?;
    let pixels = ptr::NonNull::new(bitmap.bitmapData()).context("Missing tray bitmap data")?;
    unsafe { ptr::copy_nonoverlapping(rgba.as_ptr(), pixels.as_ptr(), rgba.len()) };
    let scale = (22.0 / f64::from(height)).min(1.0);
    let size = NSSize::new(f64::from(width) * scale, f64::from(height) * scale);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(&bitmap);
    image.setTemplate(true);
    Ok(image)
}

pub(super) struct Tray {
    app: Retained<NSApplication>,
    item: Retained<NSStatusItem>,
    target: Retained<Target>,
    stop: Retained<NSMenuItem>,
    confirm: Retained<NSMenuItem>,
}

impl Tray {
    pub(super) fn new(title: &str) -> Result<Self> {
        let main = MainThreadMarker::new().context("Daemon tray requires the main thread")?;
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();

        let image = template_image()?;
        let title = NSString::from_str(title);
        let target = Target::alloc(main).set_ivars(Cell::new(None));
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };
        let menu = NSMenu::new(main);
        menu.setAutoenablesItems(false);
        // NSMenuItem keeps a weak target. The tray retains it for the menu's lifetime.
        let (stop, confirm) = unsafe {
            menu.addItemWithTitle_action_keyEquivalent(&title, None, ns_string!(""))
                .setEnabled(false);
            let add = |label: &str, action| {
                let item = menu.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(label),
                    Some(action),
                    ns_string!(""),
                );
                item.setTarget(Some(&target));
                item
            };
            add(OPEN_LABEL, sel!(openApp:));
            let stop = add(STOP_LABEL, sel!(stopDaemon:));
            let confirm = add(CONFIRM_LABEL, sel!(confirmStop:));
            confirm.setHidden(true);
            (stop, confirm)
        };
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let tray = Self {
            app,
            item,
            target,
            stop,
            confirm,
        };
        let button = tray
            .item
            .button(main)
            .context("Missing status bar button")?;
        button.setImage(Some(&image));
        button.setToolTip(Some(&title));
        tray.item.setMenu(Some(&menu));
        button.sendActionOn(NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown);
        Ok(tray)
    }

    pub(super) fn set_armed(&self, armed: bool) -> Result<()> {
        self.stop.setHidden(armed);
        self.confirm.setHidden(!armed);
        Ok(())
    }

    pub(super) fn pump(&self) -> Result<Option<Action>> {
        autoreleasepool(|_| {
            let expiration = NSDate::dateWithTimeIntervalSinceNow(0.2);
            if let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&expiration),
                unsafe { NSDefaultRunLoopMode },
                true,
            ) {
                self.app.sendEvent(&event);
            }
            Ok(self.target.ivars().take())
        })
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}
