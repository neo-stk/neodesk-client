//! The Companion's own ID next to NeoDesk Desktop (neo-stk/neodesk#616).
//!
//! Desktop and the Companion keep their configs in folders of their own,
//! each with a key pair of its own, but both derived their ID from the
//! computer's MAC address, so on one computer they had the same ID. A
//! server keeps the key it took first for an ID and refuses the other one.
//!
//! The Companion's ID now comes from the MAC address too, with other bits
//! flipped than Desktop's, so it stays the same across updates and
//! reinstalls and is never Desktop's ([`companion_id_from_mac`]). Which ID
//! a Companion uses ([`choose`]):
//!
//! - A Companion that never registered (no key pair yet) takes its own ID.
//! - A Companion that registered under Desktop's ID keeps it while Desktop
//!   is not installed on the computer: the server knows it by that ID.
//! - Once Desktop is installed next to it, the Companion takes its own ID
//!   and asks its server to move its device to it ([`Choice::Take`] with
//!   `moved_from`), which keeps the device's name, folder, policies and
//!   token on the server and frees Desktop's ID.
//! - Any other ID (one set by hand, the host name, an earlier move) stays.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/companion_id.rs`.

/// The ID stock RustDesk derives from a MAC address (hbb_common's
/// `stock_id_from_mac`).
fn stock_id_from_mac(mac: &[u8; 6]) -> u32 {
    let mut id = 0u32;
    for x in &mac[2..] {
        id = (id << 8) | (*x as u32);
    }
    id & 0x1FFF_FFFF
}

/// The bits NeoDesk Desktop flips in stock RustDesk's ID (hbb_common's
/// `neodesk_id_from_mac`).
const DESKTOP_ID_BITS: u32 = 0x0E0D_E5C0;
/// The bits the Companion flips. Neither 0 nor Desktop's, so the
/// Companion's ID is neither stock RustDesk's nor Desktop's.
const COMPANION_ID_BITS: u32 = 0x0C0B_A7E5;

/// The ID NeoDesk Desktop derives from `mac`.
pub fn desktop_id_from_mac(mac: &[u8; 6]) -> u32 {
    stock_id_from_mac(mac) ^ DESKTOP_ID_BITS
}

/// The Companion's own ID for `mac`.
pub fn companion_id_from_mac(mac: &[u8; 6]) -> u32 {
    stock_id_from_mac(mac) ^ COMPANION_ID_BITS
}

/// What the Companion does with its ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// It keeps the ID it has.
    Keep,
    /// It takes `id`. `moved_from` is the ID its server may know it by,
    /// whose device moves to `id`.
    Take {
        id: String,
        moved_from: Option<String>,
    },
}

/// The Companion's ID for the ID it has (`stored`), whether it has a key
/// pair (`registered`: it ran and may have registered under `stored`),
/// the computer's MAC address and whether NeoDesk Desktop is installed.
pub fn choose(stored: &str, registered: bool, mac: Option<&[u8; 6]>, desktop: bool) -> Choice {
    let Some(mac) = mac else {
        // Desktop's ID comes from the MAC address too: without one there
        // is nothing to tell apart
        return Choice::Keep;
    };
    let desktop_id = desktop_id_from_mac(mac).to_string();
    if !stored.is_empty() && stored != desktop_id {
        return Choice::Keep;
    }
    let own = companion_id_from_mac(mac).to_string();
    if stored.is_empty() || !registered {
        return Choice::Take {
            id: own,
            moved_from: None,
        };
    }
    if desktop {
        return Choice::Take {
            id: own,
            moved_from: Some(desktop_id),
        };
    }
    Choice::Keep
}

/// The executable name in the Companion's IPC names: `neodesk-companion`
/// for `neodesk`, so its service pipes are not Desktop's.
pub fn companion_ipc_name(exe_name: &str) -> String {
    format!("{exe_name}-companion")
}

/// `path`, an IPC path named after `exe_name`, as the Companion names it:
/// `\\.\pipe\neodesk\query` becomes `\\.\pipe\neodesk-companion\query`.
pub fn companion_ipc_path(path: &str, exe_name: &str) -> String {
    path.replacen(exe_name, &companion_ipc_name(exe_name), 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x00, 0x15, 0x5d, 0x4a, 0x2b, 0x9c];

    fn desktop() -> String {
        desktop_id_from_mac(&MAC).to_string()
    }

    fn own() -> String {
        companion_id_from_mac(&MAC).to_string()
    }

    #[test]
    fn desktops_id_is_the_one_hbb_common_derives() {
        // hbb_common's test_id_differs_from_stock_rustdesk_on_one_computer
        // pins stock RustDesk's ID of this MAC address
        let mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
        assert_eq!(stock_id_from_mac(&mac), 0x0012_3456);
        assert_eq!(desktop_id_from_mac(&mac), 0x0012_3456 ^ 0x0E0D_E5C0);
    }

    #[test]
    fn the_companion_id_is_neither_desktops_nor_stock_rustdesks() {
        for mac in [
            MAC,
            [0; 6],
            [0xff; 6],
            [1, 2, 3, 4, 5, 6],
            [0xa0, 0xb1, 0, 0, 0, 1],
        ] {
            let own = companion_id_from_mac(&mac);
            assert_ne!(own, desktop_id_from_mac(&mac), "{mac:?}");
            assert_ne!(own, stock_id_from_mac(&mac), "{mac:?}");
            assert!(own <= 0x1FFF_FFFF, "{mac:?}: as long as Desktop's IDs");
        }
    }

    #[test]
    fn the_companion_id_is_the_same_every_time() {
        assert_eq!(companion_id_from_mac(&MAC), companion_id_from_mac(&MAC));
        assert_eq!(own(), "289508473");
    }

    #[test]
    fn a_fresh_companion_takes_its_own_id() {
        // A config without an ID, or with the one the config made on its
        // first load, and no key pair yet
        for stored in ["", desktop().as_str()] {
            for desktop_installed in [false, true] {
                assert_eq!(
                    choose(stored, false, Some(&MAC), desktop_installed),
                    Choice::Take {
                        id: own(),
                        moved_from: None
                    },
                    "{stored:?}, Desktop installed: {desktop_installed}"
                );
            }
        }
    }

    #[test]
    fn an_update_of_a_companion_alone_keeps_its_id() {
        assert_eq!(choose(&desktop(), true, Some(&MAC), false), Choice::Keep);
    }

    #[test]
    fn an_update_next_to_desktop_moves_the_companion_to_its_own_id() {
        assert_eq!(
            choose(&desktop(), true, Some(&MAC), true),
            Choice::Take {
                id: own(),
                moved_from: Some(desktop())
            }
        );
    }

    #[test]
    fn a_reinstall_keeps_the_id_the_config_kept() {
        // The config survives a reinstall: its own ID, or Desktop's of a
        // Companion alone
        assert_eq!(choose(&own(), true, Some(&MAC), true), Choice::Keep);
        assert_eq!(choose(&own(), true, Some(&MAC), false), Choice::Keep);
        assert_eq!(choose(&own(), false, Some(&MAC), false), Choice::Keep);
        assert_eq!(choose(&desktop(), true, Some(&MAC), false), Choice::Keep);
    }

    #[test]
    fn an_id_set_some_other_way_stays() {
        for stored in ["123456789", "office-pc-7", "1"] {
            assert_eq!(
                choose(stored, true, Some(&MAC), true),
                Choice::Keep,
                "{stored}"
            );
            assert_eq!(
                choose(stored, false, Some(&MAC), true),
                Choice::Keep,
                "{stored}"
            );
        }
    }

    #[test]
    fn without_a_mac_address_the_id_stays() {
        assert_eq!(choose(&desktop(), true, None, true), Choice::Keep);
        assert_eq!(choose("", false, None, true), Choice::Keep);
    }

    #[test]
    fn the_companions_pipes_are_not_desktops() {
        assert_eq!(
            companion_ipc_path(r"\\.\pipe\neodesk\query_service", "neodesk"),
            r"\\.\pipe\neodesk-companion\query_service"
        );
        assert_eq!(
            companion_ipc_path(r"\\.\pipe\neodesk\query", "neodesk"),
            r"\\.\pipe\neodesk-companion\query"
        );
    }
}
