//! USB storage and discs on Linux, from sysfs and udev's database: a USB
//! device with a mass storage interface (class 08), whether or not the
//! rule lets it in, and each optical drive (sr*) that holds a disc.

use std::path::Path;

use super::{Drive, Kind};

fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn hex(path: &Path) -> Option<u16> {
    u16::from_str_radix(&read(path)?, 16).ok()
}

/// The drives under `root` (/ on a real system).
pub fn scan(root: &Path) -> Result<Vec<Drive>, String> {
    let mut out = Vec::new();
    let usb = root.join("sys/bus/usb/devices");
    match std::fs::read_dir(&usb) {
        Ok(entries) => {
            let mut seen = Vec::new();
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for name in names {
                // Interfaces are named DEVICE:CONFIG.INTERFACE
                let Some((device, _)) = name.split_once(':') else {
                    continue;
                };
                if read(&usb.join(&name).join("bInterfaceClass")).as_deref() != Some("08")
                    || seen.contains(&device.to_owned())
                {
                    continue;
                }
                seen.push(device.to_owned());
                let dir = usb.join(device);
                let (vendor_id, product_id) =
                    (hex(&dir.join("idVendor")), hex(&dir.join("idProduct")));
                let label = [read(&dir.join("manufacturer")), read(&dir.join("product"))]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(Drive {
                    kind: Kind::Usb,
                    // Many drives have no serial number, or one they share
                    key: format!(
                        "{device}:{:04x}:{:04x}:{}",
                        vendor_id.unwrap_or_default(),
                        product_id.unwrap_or_default(),
                        read(&dir.join("serial")).unwrap_or_default()
                    ),
                    vendor_id,
                    product_id,
                    label,
                });
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("{}: {err}", usb.display())),
    }
    let block = root.join("sys/block");
    if let Ok(entries) = std::fs::read_dir(&block) {
        let mut names: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("sr"))
            .collect();
        names.sort();
        for name in names {
            let dir = block.join(&name);
            // The size is 0 without a disc
            let size: u64 = read(&dir.join("size"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if size == 0 {
                continue;
            }
            let udev = read(&dir.join("dev"))
                .and_then(|dev| read(&root.join(format!("run/udev/data/b{dev}"))))
                .unwrap_or_default();
            let property = |key: &str| {
                udev.lines()
                    .find_map(|l| l.strip_prefix(&format!("E:{key}=")))
                    .map(str::to_owned)
            };
            out.push(Drive {
                kind: Kind::Disc,
                key: format!(
                    "{name}:{}",
                    property("ID_FS_UUID").unwrap_or_else(|| size.to_string())
                ),
                vendor_id: None,
                product_id: None,
                label: property("ID_FS_LABEL").unwrap_or_default(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn usb_storage_and_discs_are_read_from_sysfs() {
        let root = std::env::temp_dir().join(format!("nd-drives-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        // A stick with two storage interfaces, a keyboard, a hub
        for (path, text) in [
            ("sys/bus/usb/devices/1-1/idVendor", "0781\n"),
            ("sys/bus/usb/devices/1-1/idProduct", "5583\n"),
            ("sys/bus/usb/devices/1-1/manufacturer", "SanDisk\n"),
            ("sys/bus/usb/devices/1-1/product", "Ultra Fit\n"),
            ("sys/bus/usb/devices/1-1/serial", "4C530001\n"),
            ("sys/bus/usb/devices/1-1:1.0/bInterfaceClass", "08\n"),
            ("sys/bus/usb/devices/1-1:1.1/bInterfaceClass", "08\n"),
            ("sys/bus/usb/devices/1-2/idVendor", "046d\n"),
            ("sys/bus/usb/devices/1-2:1.0/bInterfaceClass", "03\n"),
            ("sys/bus/usb/devices/usb1/idVendor", "1d6b\n"),
            ("sys/block/sr0/size", "1290240\n"),
            ("sys/block/sr0/dev", "11:0\n"),
            ("run/udev/data/b11:0", "E:ID_CDROM=1\nE:ID_FS_LABEL=HOLIDAY_2026\nE:ID_FS_UUID=2026-12-04-10-00-00-00\n"),
            ("sys/block/sr1/size", "0\n"),
            ("sys/block/sda/size", "1000\n"),
        ] {
            write(&root, path, text);
        }
        let drives = scan(&root).unwrap();
        assert_eq!(
            drives,
            vec![
                Drive {
                    kind: Kind::Usb,
                    key: "1-1:0781:5583:4C530001".into(),
                    vendor_id: Some(0x0781),
                    product_id: Some(0x5583),
                    label: "SanDisk Ultra Fit".into(),
                },
                Drive {
                    kind: Kind::Disc,
                    key: "sr0:2026-12-04-10-00-00-00".into(),
                    vendor_id: None,
                    product_id: None,
                    label: "HOLIDAY_2026".into(),
                },
            ]
        );
        // Another drive in the same port, both without a serial number
        std::fs::remove_file(root.join("sys/bus/usb/devices/1-1/serial")).unwrap();
        let one = scan(&root).unwrap()[0].key.clone();
        write(&root, "sys/bus/usb/devices/1-1/idProduct", "5567\n");
        assert_ne!(scan(&root).unwrap()[0].key, one);
        assert_eq!(scan(&root.join("nothing")).unwrap(), vec![]);
        std::fs::remove_dir_all(root).ok();
    }
}
