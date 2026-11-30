//! Public process correlation, never an authentication credential.
//! A PID alone does not identify a local MCP: bind it to the boot/PID namespace
//! and process start stamp, and fail closed when OS inspection is unavailable.
use std::sync::OnceLock;

pub const HEADER: &str = "x-phone-owner-process";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub domain: String,
    pub pid: u32,
    pub started: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Alive { started: u64, is_mcp: bool },
    Gone,
    Unknown,
}

pub fn owner_pid(owner: &str) -> Option<u32> {
    let mut parts = owner.strip_prefix("mcp-")?.split('-');
    let text = parts.next()?;
    let pid: u32 = text.parse().ok()?;
    if pid == 0 || pid > i32::MAX as u32 || pid.to_string() != text {
        return None;
    }
    if let Some(session) = parts.next() {
        let number: u64 = session.parse().ok()?;
        if number.to_string() != session || parts.next().is_some() {
            return None;
        }
    }
    Some(pid)
}

impl Identity {
    pub fn parse(owner: &str, header: &str) -> Option<Self> {
        let mut parts = header.split(':');
        if parts.next()? != "v1" {
            return None;
        }
        let domain = parts.next()?;
        if domain.is_empty()
            || domain.len() > 160
            || !domain
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._/".contains(&c))
        {
            return None;
        }
        let pid = parts.next()?.parse().ok()?;
        let started = parts.next()?.parse().ok()?;
        if parts.next().is_some() || owner_pid(owner) != Some(pid) || started == 0 {
            return None;
        }
        Some(Self {
            domain: domain.to_string(),
            pid,
            started,
        })
    }

    pub fn header(&self) -> String {
        format!("v1:{}:{}:{}", self.domain, self.pid, self.started)
    }

    pub fn verified_by(&self, domain: Option<&str>, probe: Probe) -> bool {
        domain == Some(self.domain.as_str())
            && matches!(probe, Probe::Alive { started, is_mcp: true } if started == self.started)
    }

    pub fn stale_by(&self, domain: Option<&str>, probe: Probe) -> bool {
        if domain != Some(self.domain.as_str()) {
            return false;
        }
        match probe {
            Probe::Gone => true,
            Probe::Alive { started, is_mcp } => started != self.started || !is_mcp,
            Probe::Unknown => false,
        }
    }

    pub fn stale_here(&self) -> bool {
        if domain() != Some(self.domain.as_str()) {
            return false;
        }
        self.stale_by(domain(), probe(self.pid))
    }
}

pub fn current_header(owner: &str) -> Option<String> {
    static CURRENT: OnceLock<Option<Identity>> = OnceLock::new();
    let pid = std::process::id();
    if owner_pid(owner) != Some(pid) {
        return None;
    }
    CURRENT
        .get_or_init(|| match probe(pid) {
            Probe::Alive { started, .. } => Some(Identity {
                domain: domain()?.to_string(),
                pid,
                started,
            }),
            _ => None,
        })
        .as_ref()
        .filter(|identity| identity.pid == pid)
        .map(Identity::header)
}

pub fn domain() -> Option<&'static str> {
    static DOMAIN: OnceLock<Option<String>> = OnceLock::new();
    DOMAIN.get_or_init(read_domain).as_deref()
}

#[cfg(target_os = "macos")]
fn read_domain() -> Option<String> {
    let mut bytes = [0u8; 128];
    let mut len = bytes.len();
    let result = unsafe {
        libc::sysctlbyname(
            b"kern.bootsessionuuid\0".as_ptr().cast(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len > bytes.len() {
        return None;
    }
    let value = std::str::from_utf8(bytes[..len].split(|b| *b == 0).next()?)
        .ok()?
        .trim();
    valid_boot(value).then(|| format!("mac/{}", value.to_ascii_lowercase()))
}

#[cfg(target_os = "linux")]
fn read_domain() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = boot.trim();
    let namespace = std::fs::metadata("/proc/self/ns/pid").ok()?.ino();
    (valid_boot(boot) && namespace > 0)
        .then(|| format!("linux/{}/{namespace}", boot.to_ascii_lowercase()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn read_domain() -> Option<String> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn valid_boot(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

pub fn probe(pid: u32) -> Probe {
    if pid == 0 || pid > i32::MAX as u32 {
        return Probe::Unknown;
    }
    platform_probe(pid)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn gone_or_unknown(pid: u32) -> Probe {
    if unsafe { libc::kill(pid as i32, 0) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        Probe::Gone
    } else {
        Probe::Unknown
    }
}

#[cfg(target_os = "macos")]
fn platform_probe(pid: u32) -> Probe {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let received = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if received != size {
        return gone_or_unknown(pid);
    }
    if info.pbi_status == libc::SZOMB {
        return Probe::Gone;
    }
    let started = info
        .pbi_start_tvsec
        .saturating_mul(1_000_000)
        .saturating_add(info.pbi_start_tvusec);
    if started == 0 {
        return Probe::Unknown;
    }
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len =
        unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if len <= 0 || len as usize > path.len() {
        return gone_or_unknown(pid);
    }
    let Some(raw) = path[..len as usize].split(|c| *c == 0).next() else {
        return Probe::Unknown;
    };
    let Ok(path) = std::str::from_utf8(raw) else {
        return Probe::Unknown;
    };
    let is_mcp = std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("iphone-use-mcp");
    Probe::Alive { started, is_mcp }
}

#[cfg(target_os = "linux")]
fn platform_probe(pid: u32) -> Probe {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return gone_or_unknown(pid);
    };
    let Some((_, rest)) = stat.rsplit_once(") ") else {
        return Probe::Unknown;
    };
    if rest.split_whitespace().next() == Some("Z") {
        return Probe::Gone;
    }
    let Some(started) = rest
        .split_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
    else {
        return Probe::Unknown;
    };
    let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return gone_or_unknown(pid);
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Probe::Unknown;
    };
    Probe::Alive {
        started,
        is_mcp: name.strip_suffix(" (deleted)").unwrap_or(name) == "iphone-use-mcp",
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_probe(_: u32) -> Probe {
    Probe::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn process_names_are_exact_and_session_suffixes_are_supported() {
        assert_eq!(owner_pid("mcp-123"), Some(123));
        assert_eq!(owner_pid("mcp-123-4"), Some(123));
        for name in [
            "mcp-0",
            "mcp-01",
            "mcp-123-01",
            "mcp-123-extra",
            "mcp-123-4-5",
            "other-123",
            "mcp-2147483648",
        ] {
            assert_eq!(owner_pid(name), None, "{name}");
        }
    }
    #[test]
    fn identity_never_reclaims_foreign_or_unproven_processes() {
        let id = Identity {
            domain: "host/boot".into(),
            pid: 123,
            started: 9,
        };
        for state in [
            Probe::Gone,
            Probe::Unknown,
            Probe::Alive {
                started: 10,
                is_mcp: false,
            },
        ] {
            assert!(!id.stale_by(Some("different/boot"), state));
            assert!(!id.stale_by(None, state));
        }
        assert!(!id.stale_by(Some("host/boot"), Probe::Unknown));
        assert!(!id.stale_by(
            Some("host/boot"),
            Probe::Alive {
                started: 9,
                is_mcp: true
            }
        ));
        assert!(id.stale_by(Some("host/boot"), Probe::Gone));
        assert!(id.stale_by(
            Some("host/boot"),
            Probe::Alive {
                started: 10,
                is_mcp: true
            }
        ));
        assert!(id.stale_by(
            Some("host/boot"),
            Probe::Alive {
                started: 9,
                is_mcp: false
            }
        ));
        assert!(id.verified_by(
            Some("host/boot"),
            Probe::Alive {
                started: 9,
                is_mcp: true
            }
        ));
        assert!(!id.verified_by(
            Some("host/boot"),
            Probe::Alive {
                started: 10,
                is_mcp: true
            }
        ));
    }
    #[test]
    fn headers_bind_owner_pid_and_reject_malformed_metadata() {
        let id = Identity::parse("mcp-123", "v1:host/boot:123:9").unwrap();
        assert_eq!(Identity::parse("mcp-123-4", &id.header()), Some(id));
        for bad in [
            "v1:host/boot:124:9",
            "v1:host/boot:123:0",
            "v2:host/boot:123:9",
            "v1:host/boot:123:9:extra",
            "v1:host boot:123:9",
            "v1::123:9",
        ] {
            assert!(Identity::parse("mcp-123", bad).is_none(), "{bad}");
        }
        assert_eq!(probe(0), Probe::Unknown);
        assert_eq!(probe(u32::MAX), Probe::Unknown);
    }
    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn the_current_process_has_a_stable_nonzero_start_stamp_and_domain() {
        assert!(domain().is_some());
        let Probe::Alive { started, .. } = probe(std::process::id()) else {
            panic!("current process must be inspectable");
        };
        assert!(started > 0);
        let owner = format!("mcp-{}", std::process::id());
        let header = current_header(&owner).unwrap();
        assert_eq!(Identity::parse(&owner, &header).unwrap().started, started);
        assert_eq!(current_header(&owner), Some(header));
    }
}
