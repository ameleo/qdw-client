// SPDX-License-Identifier: GPL-3.0-only

//! The session's devices menu, from the window menu and the connection bar, as Windows App's
//! devices: the USB devices of this machine the guest may get, then the network's printers,
//! each checked once in the guest, a click sending it or taking it back; and those that go
//! always, at each connection.
//!
//! Only the USB devices the user may give away are listed (see [`usb::candidates`]): never this
//! machine's mouse, keyboard nor Bluetooth adapter.
//!
//! Above them, as the server's map says (`DeviceMap`): how many of the VM's USB slots are taken,
//! which USB devices, cameras and printers share, what holds one and is not this connection's
//! (a camera kept for an earlier connection to come back), and this connection's cameras, used
//! by an application or not. With no slot free, nothing more can be sent.

use qdw_protocol::v1::{DeviceMap, guest_device};
use qdwc_core::ipp::Printer;
use qdwc_core::{tr, trf};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MB_ICONWARNING, MB_OK,
    MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MessageBoxW,
    SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
};
use windows::core::HSTRING;

use crate::printers::{self, WindowsPrinters};
use crate::usb::{self, WindowsUsb};

enum Choice {
    Redirect(usb::Candidate),
    GiveBack(u32),
    /// The model, its name, and whether it is redirected always from now on.
    Always(u16, u16, String, bool),
    Plug(Printer),
    Unplug(u32),
    /// The printer's key, its name, and whether it goes always from now on.
    AlwaysPrinter(String, String, bool),
    /// Asks for a printer's address.
    AddPrinter,
    /// Forgets the printer added at this URI.
    ForgetPrinter(String),
}

/// Menu items and what each does: an item's id is its index plus one.
struct Items {
    choices: Vec<Choice>,
}

impl Items {
    fn add(&mut self, menu: HMENU, flags: MENU_ITEM_FLAGS, text: &str, choice: Option<Choice>) {
        let id = match choice {
            Some(choice) => {
                self.choices.push(choice);
                self.choices.len()
            }
            None => 0,
        };
        // SAFETY: a menu we created; the text is copied by Windows.
        let _ = unsafe { AppendMenuW(menu, MF_STRING | flags, id, &HSTRING::from(text)) };
    }
}

fn separator(menu: HMENU) {
    // SAFETY: a menu we created.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) };
}

/// The models to list under "always": remembered, in the guest, or plugged in.
fn models(
    remembered: &[(u16, u16, String)],
    redirected: &[usb::Redirected],
    candidates: &[usb::Candidate],
) -> Vec<(u16, u16, String, bool)> {
    let mut models: Vec<(u16, u16, String, bool)> = remembered
        .iter()
        .map(|(v, p, name)| (*v, *p, name.clone(), true))
        .collect();
    let others = redirected
        .iter()
        .map(|r| (r.vendor_id, r.product_id, r.name.clone()))
        .chain(
            candidates
                .iter()
                .map(|c| (c.vendor_id, c.product_id, c.name.clone())),
        );
    for (v, p, name) in others {
        if !models.iter().any(|m| m.0 == v && m.1 == p) {
            models.push((v, p, name, false));
        }
    }
    models.sort_by(|a, b| a.2.cmp(&b.2));
    models
}

/// The printers to list under "always": remembered, in the guest, or found, by key.
fn printer_choices(
    remembered: &[(String, String)],
    plugged: &[(u32, Printer)],
    found: &[Printer],
) -> Vec<(String, String, bool)> {
    let mut choices: Vec<(String, String, bool)> = remembered
        .iter()
        .map(|(key, name)| (key.clone(), name.clone(), true))
        .collect();
    for printer in plugged.iter().map(|(_, p)| p).chain(found) {
        if !choices.iter().any(|c| c.0 == printer.key()) {
            choices.push((printer.key().to_owned(), printer.name.clone(), false));
        }
    }
    choices.sort_by(|a, b| a.1.cmp(&b.1));
    choices
}

/// What the server's map of the VM's USB slots shows, as the menu says it.
#[derive(Debug, PartialEq, Eq)]
struct SlotsView {
    /// How many slots are taken, of all.
    header: String,
    /// No slot is free: nothing more can go.
    full: bool,
    /// What holds a slot and is not this connection's.
    others: Vec<String>,
    /// This connection's cameras, and whether an application uses each.
    cameras: Vec<String>,
}

fn name_of(device: &guest_device::Device) -> &str {
    match device {
        guest_device::Device::Usb(usb) => &usb.name,
        guest_device::Device::Printer(printer) => &printer.name,
        guest_device::Device::Camera(camera) => &camera.name,
    }
}

fn slots_view(map: &DeviceMap) -> SlotsView {
    let taken = map.devices.len();
    let slots = map.usb_slots;
    let plural = if taken > 1 { "s" } else { "" };
    let header = trf!(
        "Ports USB de la VM : {taken} sur {slots} occupé{plural}",
        "USB ports of the VM: {taken} of {slots} in use"
    );
    let mut others = Vec::new();
    let mut cameras = Vec::new();
    for device in &map.devices {
        let in_use = matches!(
            &device.device,
            Some(guest_device::Device::Camera(camera)) if camera.in_use
        );
        let in_use = if in_use {
            tr!(", utilisée par une application", ", used by an application")
        } else {
            ""
        };
        if device.kept {
            others.push(match &device.device {
                Some(d) => trf!(
                    "{} (connexion précédente{in_use})",
                    "{} (previous connection{in_use})",
                    name_of(d)
                ),
                None => trf!(
                    "Port {} occupé par une autre connexion",
                    "Port {} used by another connection",
                    device.slot
                ),
            });
        } else if let Some(guest_device::Device::Camera(camera)) = &device.device {
            cameras.push(if in_use.is_empty() {
                camera.name.clone()
            } else {
                trf!(
                    "{} (utilisée par une application)",
                    "{} (used by an application)",
                    camera.name
                )
            });
        }
    }
    SlotsView {
        header,
        full: taken >= map.usb_slots as usize,
        others,
        cameras,
    }
}

/// Which of the bar's menus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    Usb,
    Printers,
}

/// Shows the menu under the pointer and does what the user picks; `map` is the server's map of
/// the VM's USB slots, once it said it.
pub fn show(
    owner: HWND,
    which: Menu,
    usb: &WindowsUsb,
    printers: &WindowsPrinters,
    map: Option<DeviceMap>,
) {
    let slots = map.as_ref().map(slots_view);
    let full = slots.as_ref().is_some_and(|s| s.full);
    let unavailable = usb::unavailable();
    let usb_in_session = usb.in_session();
    let redirected = usb.redirected();
    let candidates = usb::candidates();
    let remembered = usb::always::list();
    let can_redirect = unavailable.is_none() && usb_in_session;
    let settings = crate::settings::current();
    let printers_in_session = printers.in_session();
    let plugged = printers.plugged();
    let found: Vec<Printer> = printers
        .found()
        .into_iter()
        .filter(|f| !plugged.iter().any(|(_, p)| p.key() == f.key()))
        .collect();
    let remembered_printers = printers::always::list();
    let added = printers.added();
    let mut items = Items {
        choices: Vec::new(),
    };
    // SAFETY: menus we create, shown over our own window, destroyed below.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let Ok(always) = CreatePopupMenu() else {
            let _ = DestroyMenu(menu);
            return;
        };
        let note = match which {
            Menu::Usb => match unavailable {
                _ if !settings.usb => Some(tr!(
                    "Périphériques USB désactivés dans les paramètres",
                    "USB devices are turned off in the settings"
                )),
                Some(why) => Some(why),
                None if !usb_in_session => Some(tr!(
                    "Ce bureau n'accepte pas de périphérique USB",
                    "This desktop does not accept USB devices"
                )),
                None => None,
            },
            Menu::Printers if !settings.printers => Some(tr!(
                "Imprimantes désactivées dans les paramètres",
                "Printers are turned off in the settings"
            )),
            Menu::Printers if !printers_in_session => Some(tr!(
                "Ce bureau n'accepte pas d'imprimante",
                "This desktop does not accept printers"
            )),
            Menu::Printers => None,
        };
        if let Some(note) = note {
            items.add(menu, MF_GRAYED, note, None);
            separator(menu);
        }
        // The VM's ports, which USB devices, printers and cameras share: shown with the USB
        // devices; the printers' menu says only that none is free.
        if let Some(slots) = &slots
            && which == Menu::Printers
        {
            if slots.full {
                items.add(
                    menu,
                    MF_GRAYED,
                    tr!(
                        "Tous les ports de la VM sont occupés : retirez un périphérique d'abord",
                        "All the ports of the VM are in use: remove a device first"
                    ),
                    None,
                );
                separator(menu);
            }
        } else if let Some(slots) = &slots {
            items.add(menu, MF_GRAYED, &slots.header, None);
            if slots.full {
                items.add(
                    menu,
                    MF_GRAYED,
                    tr!(
                        "Tous les ports sont occupés : retirez un périphérique d'abord",
                        "All the ports are in use: remove a device first"
                    ),
                    None,
                );
            }
            for other in slots.others.iter().chain(&slots.cameras) {
                items.add(menu, MF_GRAYED, other, None);
            }
            separator(menu);
        }
        match which {
            Menu::Usb => {
                let grayed = if can_redirect {
                    MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                };
                // A device more needs a free slot.
                let plug_flags = if full { MF_GRAYED } else { grayed };
                for device in &redirected {
                    items.add(
                        menu,
                        MF_CHECKED | grayed,
                        &device.name,
                        Some(Choice::GiveBack(device.id)),
                    );
                }
                for device in &candidates {
                    items.add(
                        menu,
                        plug_flags,
                        &device.name,
                        Some(Choice::Redirect(device.clone())),
                    );
                }
                if redirected.is_empty() && candidates.is_empty() {
                    items.add(
                        menu,
                        MF_GRAYED,
                        tr!(
                            "Aucun périphérique USB à rediriger",
                            "No USB device to redirect"
                        ),
                        None,
                    );
                }
                for (vendor_id, product_id, name, on) in
                    models(&remembered, &redirected, &candidates)
                {
                    let text = format!("{name} ({vendor_id:04x}:{product_id:04x})");
                    let checked = if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
                    items.add(
                        always,
                        checked,
                        &text,
                        Some(Choice::Always(vendor_id, product_id, name, !on)),
                    );
                }
            }
            Menu::Printers => {
                let grayed = if printers_in_session {
                    MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                };
                for (id, printer) in &plugged {
                    items.add(
                        menu,
                        MF_CHECKED | grayed,
                        &printer.name,
                        Some(Choice::Unplug(*id)),
                    );
                }
                let plug_flags = if full { MF_GRAYED } else { grayed };
                for printer in &found {
                    items.add(
                        menu,
                        plug_flags,
                        &printer.name,
                        Some(Choice::Plug(printer.clone())),
                    );
                }
                if settings.printers && plugged.is_empty() && found.is_empty() {
                    items.add(
                        menu,
                        MF_GRAYED,
                        tr!("Aucune imprimante trouvée", "No printer found"),
                        None,
                    );
                }
                if settings.printers {
                    separator(menu);
                    items.add(
                        menu,
                        MENU_ITEM_FLAGS(0),
                        tr!(
                            "Ajouter une imprimante par adresse…",
                            "Add a printer by address…"
                        ),
                        Some(Choice::AddPrinter),
                    );
                }
                if settings.printers
                    && !added.is_empty()
                    && let Ok(forget) = CreatePopupMenu()
                {
                    for (uri, name) in &added {
                        let text = if name.is_empty() {
                            uri.clone()
                        } else {
                            format!("{name} ({uri})")
                        };
                        items.add(
                            forget,
                            MENU_ITEM_FLAGS(0),
                            &text,
                            Some(Choice::ForgetPrinter(uri.clone())),
                        );
                    }
                    let _ = AppendMenuW(
                        menu,
                        MF_POPUP,
                        forget.0 as usize,
                        &HSTRING::from(tr!(
                            "Retirer une imprimante ajoutée",
                            "Remove an added printer"
                        )),
                    );
                }
                for (key, name, on) in printer_choices(&remembered_printers, &plugged, &found) {
                    let checked = if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
                    items.add(
                        always,
                        checked,
                        &name,
                        Some(Choice::AlwaysPrinter(key, name.clone(), !on)),
                    );
                }
            }
        }
        separator(menu);
        let always_flags = if items
            .choices
            .iter()
            .any(|c| matches!(c, Choice::Always(..) | Choice::AlwaysPrinter(..)))
        {
            MF_POPUP
        } else {
            MF_POPUP | MF_GRAYED
        };
        let always_label = match which {
            Menu::Usb => tr!("Toujours rediriger", "Always redirect"),
            Menu::Printers => tr!("Toujours brancher", "Always connect"),
        };
        let _ = AppendMenuW(
            menu,
            always_flags,
            always.0 as usize,
            &HSTRING::from(always_label),
        );
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // The menu closes when the user clicks elsewhere only if its owner is in front.
        let _ = SetForegroundWindow(owner);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            at.x,
            at.y,
            None,
            owner,
            None,
        );
        // Destroys the submenu with it.
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    };
    let Some(choice) = chosen
        .checked_sub(1)
        .and_then(|index| items.choices.into_iter().nth(index))
    else {
        return;
    };
    match choice {
        Choice::Redirect(device) => usb.redirect(&device),
        Choice::GiveBack(id) => usb.give_back(id),
        Choice::Always(vendor_id, product_id, name, on) => {
            usb::always::set(vendor_id, product_id, &name, on);
            let in_guest = redirected
                .iter()
                .any(|r| r.vendor_id == vendor_id && r.product_id == product_id);
            if on && can_redirect && !in_guest {
                usb.redirect_model(vendor_id, product_id);
            }
        }
        Choice::Plug(printer) => printers.plug(&printer),
        Choice::Unplug(id) => printers.unplug(id),
        Choice::AlwaysPrinter(key, name, on) => {
            printers::always::set(&key, &name, on);
            if on {
                printers.plug_remembered();
            }
        }
        Choice::AddPrinter => add_printer(owner, printers),
        Choice::ForgetPrinter(uri) => printers.forget(&uri),
    }
}

fn add_title() -> &'static str {
    tr!("Ajouter une imprimante", "Add a printer")
}

/// Asks for a printer's address, then looks for it: the user is told when it does not answer.
fn add_printer(owner: HWND, printers: &WindowsPrinters) {
    let Some(address) = crate::ask::ask(
        owner,
        add_title(),
        tr!(
            "Adresse IP ou nom de l'imprimante, ou son URI IPP\n(par exemple 10.0.0.20 ou ipp://imprimante:631/ipp/print)",
            "IP address or name of the printer, or its IPP URI\n(for example 10.0.0.20 or ipp://printer:631/ipp/print)"
        ),
        tr!("Ajouter", "Add"),
        "",
    ) else {
        return;
    };
    let address = address.trim().to_owned();
    if address.is_empty() {
        return;
    }
    // The user is told from the search's thread, over the window: its handle crosses threads,
    // the window itself is not `Send`.
    let owner_handle = owner.0 as isize;
    let typed = address.clone();
    printers.add(&address, move |found| {
        if let Err(error) = found {
            log::info!("printers: nothing at {typed}: {error}");
            let text = trf!(
                "Aucune imprimante IPP ne répond à l'adresse {typed}.\n\n\
                 Vérifiez l'adresse et que cet ordinateur peut joindre l'imprimante.",
                "No IPP printer answers at {typed}.\n\n\
                 Check the address, and that this computer can reach the printer."
            );
            // SAFETY: the window outlives the session's menus; MessageBoxW runs its own loop.
            unsafe {
                MessageBoxW(
                    Some(HWND(owner_handle as *mut _)),
                    &HSTRING::from(text),
                    &HSTRING::from(add_title()),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_list_each_once_the_remembered_checked() {
        let remembered = vec![(0x1050, 0x0407, "YubiKey".to_owned())];
        let redirected = vec![usb::Redirected {
            id: 2,
            vendor_id: 0x1050,
            product_id: 0x0407,
            name: "YubiKey OTP+FIDO+CCID".into(),
        }];
        let candidates = vec![usb::Candidate {
            instance_id: "USB\\VID_FFFF&PID_5678\\1".into(),
            vendor_id: 0xffff,
            product_id: 0x5678,
            name: "Disk 2.0".into(),
        }];
        let models = models(&remembered, &redirected, &candidates);
        assert_eq!(
            models,
            vec![
                (0xffff, 0x5678, "Disk 2.0".to_owned(), false),
                (0x1050, 0x0407, "YubiKey".to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_map_tells_the_slots_the_others_and_the_cameras() {
        use qdw_protocol::v1::{GuestCamera, GuestDevice, GuestPrinter, GuestUsbDevice};
        let device = |slot: &str, kept: bool, device: Option<guest_device::Device>| GuestDevice {
            slot: slot.into(),
            kept,
            device,
        };
        let map = DeviceMap {
            usb_slots: 4,
            devices: vec![
                device(
                    "usbredir0",
                    false,
                    Some(guest_device::Device::Usb(GuestUsbDevice {
                        device: 1,
                        vendor_id: 0x1050,
                        product_id: 0x0407,
                        name: "YubiKey".into(),
                    })),
                ),
                device(
                    "usbredir1",
                    false,
                    Some(guest_device::Device::Camera(GuestCamera {
                        id: 2,
                        name: "Integrated Camera".into(),
                        in_use: true,
                    })),
                ),
                device(
                    "usbredir2",
                    true,
                    Some(guest_device::Device::Camera(GuestCamera {
                        id: 0,
                        name: "Logitech C920".into(),
                        in_use: false,
                    })),
                ),
                device("usbredir3", true, None),
            ],
        };
        assert_eq!(
            slots_view(&map),
            SlotsView {
                header: "USB ports of the VM: 4 of 4 in use".into(),
                full: true,
                others: vec![
                    "Logitech C920 (previous connection)".into(),
                    "Port usbredir3 used by another connection".into(),
                ],
                cameras: vec!["Integrated Camera (used by an application)".into()],
            }
        );
        let one = DeviceMap {
            usb_slots: 2,
            devices: vec![device(
                "usbredir0",
                false,
                Some(guest_device::Device::Printer(GuestPrinter {
                    id: 1,
                    name: "Sharp".into(),
                    uuid: String::new(),
                })),
            )],
        };
        let view = slots_view(&one);
        assert_eq!(view.header, "USB ports of the VM: 1 of 2 in use");
        assert!(!view.full);
        assert!(view.others.is_empty() && view.cameras.is_empty());
    }

    fn printer(uuid: &str, name: &str) -> Printer {
        Printer {
            scanner: None,
            uri: format!("ipp://10.0.0.{}:631/ipp/print", name.len()),
            device_id: "MFG:HP;MDL:Test;".into(),
            uuid: uuid.into(),
            name: name.into(),
        }
    }

    #[test]
    fn printers_list_each_once_the_remembered_checked() {
        let remembered = vec![("urn:uuid:1".to_owned(), "Office".to_owned())];
        let plugged = vec![(3, printer("urn:uuid:1", "Office printer"))];
        let found = vec![printer("urn:uuid:2", "Hall"), printer("", "Lab")];
        assert_eq!(
            printer_choices(&remembered, &plugged, &found),
            vec![
                ("urn:uuid:2".to_owned(), "Hall".to_owned(), false),
                (
                    "ipp://10.0.0.3:631/ipp/print".to_owned(),
                    "Lab".to_owned(),
                    false
                ),
                ("urn:uuid:1".to_owned(), "Office".to_owned(), true),
            ]
        );
    }
}
