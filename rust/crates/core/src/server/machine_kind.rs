//! Best-effort host icon hint. Cache unknown results too.
use tokio::sync::OnceCell;

pub(super) async fn get() -> Option<&'static str> {
    static KIND: OnceCell<Option<&str>> = OnceCell::const_new();
    *KIND.get_or_init(detect).await
}

#[cfg(any(target_os = "macos", test))]
async fn mac(mut probe: impl AsyncFnMut(&str, &[&str]) -> Option<String>) -> Option<&'static str> {
    // Apple Silicon may expose only a generic ID on the expert node.
    for args in [
        &["-rd1", "-c", "IOPlatformExpertDevice"][..],
        &[
            "-r",
            "-c",
            "IOPlatformDevice",
            "-k",
            "product-name",
            "-d",
            "1",
        ],
    ] {
        let Some(output) = probe("/usr/sbin/ioreg", args).await else {
            continue;
        };
        let property = |key: &str| {
            output.lines().find_map(|line| {
                let (name, value) = line.split_once('=')?;
                if !name.trim_end().ends_with(key) {
                    return None;
                }
                let value = value
                    .trim()
                    .strip_prefix("<\"")?
                    .strip_suffix("\">")?
                    .trim();
                (!value.is_empty()).then_some(value)
            })
        };
        if let Some(kind) = property("\"product-name\"")
            .or_else(|| property("\"model\""))
            .and_then(mac_model)
        {
            return Some(kind);
        }
    }
    mac_model(&probe("/usr/sbin/sysctl", &["-n", "hw.model"]).await?)
}

#[cfg(any(target_os = "macos", test))]
fn mac_model(model: &str) -> Option<&'static str> {
    let model = model.to_ascii_lowercase().replace(' ', "");
    [
        ("macbook", "laptop"),
        ("macmini", "mini"),
        ("imac", "desktop"),
        ("macstudio", "workstation"),
        ("macpro", "workstation"),
    ]
    .into_iter()
    .find_map(|(name, kind)| model.contains(name).then_some(kind))
}

#[cfg(target_os = "macos")]
async fn detect() -> Option<&'static str> {
    mac(async |path, args| {
        let mut command = tokio::process::Command::new(path);
        command.args(args).kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_millis(1500), command.output())
            .await
            .ok()?
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    })
    .await
}

#[cfg(target_os = "linux")]
async fn detect() -> Option<&'static str> {
    tokio::task::spawn_blocking(|| {
        let read = |path: &str| {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .replace('\0', "")
        };
        let dmi = ["sys_vendor", "product_name", "bios_vendor", "board_vendor"]
            .map(|field| read(&format!("/sys/class/dmi/id/{field}")))
            .join(" ");
        linux(
            std::path::Path::new("/.dockerenv").exists()
                || std::path::Path::new("/run/.containerenv").exists(),
            &read("/proc/version"),
            &read("/proc/device-tree/model"),
            &dmi,
            &read("/sys/class/dmi/id/chassis_type"),
        )
    })
    .await
    .ok()
    .flatten()
}

#[cfg(any(target_os = "linux", test))]
fn linux(
    container: bool,
    version: &str,
    model: &str,
    dmi: &str,
    chassis: &str,
) -> Option<&'static str> {
    let matches = |s: &str, markers: &[&str]| {
        let s = s.to_ascii_lowercase();
        markers.iter().any(|m| s.contains(m))
    };
    if container {
        return Some("container");
    }
    if matches(version, &["microsoft", "wsl"]) {
        return Some("desktop");
    }
    if matches(
        model,
        &[
            "raspberry pi",
            "orange pi",
            "banana pi",
            "rock pi",
            "jetson",
            "beaglebone",
            "odroid",
            "pine64",
            "radxa",
        ],
    ) {
        return Some("board");
    }
    if matches(
        dmi,
        &[
            "amazon",
            "aws",
            "ec2",
            "google",
            "gce",
            "digitalocean",
            "hetzner",
            "linode",
            "akamai",
            "vultr",
            "ovh",
            "scaleway",
            "oracle",
            "qemu",
            "kvm",
            "vmware",
            "virtualbox",
            "xen",
            "bochs",
            "parallels",
            "proxmox",
            "hyper-v",
            "virtual machine",
            "openstack",
            "upcloud",
            "fly.io",
        ],
    ) {
        return Some("cloud");
    }
    match chassis.trim().parse::<u8>().ok()? {
        8..=11 | 14 | 30..=32 => Some("laptop"),
        35 => Some("mini"),
        3..=7 | 13 | 15 | 16 => Some("desktop"),
        17 | 23 | 25 | 28 | 29 => Some("server"),
        _ => None,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn detect() -> Option<&'static str> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn machine_kind_mac_stops_at_first_identifiable_node() {
        let generic = r#""model" = <"Mac15,7">"#;
        let product =
            "  \"model\" = <\"Mac15,7\">\n  \"product-name\" = <\"MacBook Pro (16-inch)\">";
        for (outputs, expected) in [
            (vec![Some(product)], Some("laptop")),
            (vec![Some(generic), Some(product)], Some("laptop")),
            (vec![Some(generic), None, Some("Macmini9,1")], Some("mini")),
            (vec![None, None, Some("Mac15,7")], None),
        ] {
            let mut outputs = outputs.into_iter();
            let mut calls = vec![];
            let kind = mac(async |path, args| {
                calls.push((path.to_owned(), args.join(" ")));
                outputs.next().expect("extra probe").map(str::to_owned)
            })
            .await;
            assert_eq!(kind, expected);
            assert_eq!(outputs.len(), 0);
            if calls.len() >= 2 {
                assert!(calls[1].1.contains("IOPlatformDevice"));
            }
            if calls.len() == 3 {
                assert!(calls[2].0.ends_with("sysctl"));
            }
        }
    }

    #[test]
    fn machine_kind_linux_precedence() {
        assert_eq!(linux(true, "", "", "QEMU", "17"), Some("container"));
        assert_eq!(linux(false, "Microsoft", "", "QEMU", "17"), Some("desktop"));
        assert_eq!(
            linux(false, "", "Raspberry Pi", "QEMU", "17"),
            Some("board")
        );
        assert_eq!(linux(false, "", "", "QEMU", "17"), Some("cloud"));
        for (code, kind) in [
            ("10", "laptop"),
            ("35", "mini"),
            ("3", "desktop"),
            ("23", "server"),
        ] {
            assert_eq!(linux(false, "", "", "", code), Some(kind));
        }
        assert_eq!(linux(false, "", "", "", ""), None);
    }
}
