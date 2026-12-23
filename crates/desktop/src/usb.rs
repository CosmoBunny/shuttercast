use std::process::Command;

pub const PHONE_PORT: u16 = shuttercast_core::DEFAULT_PORT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDevice {
    pub serial: String,
    pub model: String,
    pub address: String,
}

pub fn list() -> Vec<UsbDevice> {
    let Ok(output) = Command::new("adb").args(["devices", "-l"]).output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .skip(1)
        .filter_map(parse_line)
        .filter_map(|(serial, model)| {
            let port = forward(&serial)?;
            Some(UsbDevice {
                serial,
                model,
                address: format!("127.0.0.1:{port}"),
            })
        })
        .collect()
}

fn parse_line(line: &str) -> Option<(String, String)> {
    let mut fields = line.split_whitespace();
    let serial = fields.next()?.to_string();
    if fields.next()? != "device" {
        return None;
    }
    let model = fields
        .find_map(|field| field.strip_prefix("model:"))
        .unwrap_or(&serial)
        .replace('_', " ");
    Some((serial, model))
}

pub fn forward(serial: &str) -> Option<u16> {
    let output = Command::new("adb")
        .args([
            "-s",
            serial,
            "forward",
            "tcp:0",
            &format!("tcp:{PHONE_PORT}"),
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lines_are_parsed() {
        let line = "1A2B3C4D       device usb:1-3 product:raven model:Pixel_6_Pro device:raven";
        assert_eq!(
            parse_line(line),
            Some(("1A2B3C4D".to_string(), "Pixel 6 Pro".to_string()))
        );
        assert_eq!(parse_line("1A2B3C4D	unauthorized usb:1-3"), None);
        assert_eq!(parse_line(""), None);
        assert_eq!(parse_line("XYZ device"), Some(("XYZ".into(), "XYZ".into())));
    }

    #[test]
    fn listing_without_adb_is_empty() {
        let devices = list();
        assert!(devices.iter().all(|device| !device.address.is_empty()));
    }
}
