pub mod guest {
    pub mod v1 {
        tonic::include_proto!("spawn.guest.v1");
    }
}

use guest::v1::ProtocolVersion;

pub const GUEST_VSOCK_PORT: u32 = 1024;

pub const GUEST_TCP_PORT: u16 = 1024;

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 7 };

pub fn is_compatible(host: &ProtocolVersion, guest: &ProtocolVersion) -> bool {
    host.major == guest.major && host.minor.abs_diff(guest.minor) <= 2
}

pub fn version_string(version: &ProtocolVersion) -> String {
    format!("{}.{}", version.major, version.minor)
}

pub fn parse_version(text: &str) -> Option<ProtocolVersion> {
    let (major, minor) = text.split_once('.')?;
    Some(ProtocolVersion {
        major: major.parse().ok()?,
        minor: minor.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(major: u32, minor: u32) -> ProtocolVersion {
        ProtocolVersion { major, minor }
    }

    #[test]
    fn accepts_up_to_two_minor_versions_apart_in_either_direction() {
        assert!(is_compatible(&v(1, 5), &v(1, 5)));
        assert!(is_compatible(&v(1, 5), &v(1, 3)));
        assert!(is_compatible(&v(1, 3), &v(1, 5)));
        assert!(!is_compatible(&v(1, 5), &v(1, 2)));
        assert!(!is_compatible(&v(1, 2), &v(1, 5)));
    }

    #[test]
    fn versions_read_back_as_written() {
        assert_eq!(parse_version(&version_string(&v(0, 6))), Some(v(0, 6)));
        assert_eq!(parse_version("12.345"), Some(v(12, 345)));
        for bad in ["", "1", "1.", ".2", "a.b", "1.2.3", "-1.2"] {
            assert_eq!(parse_version(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn rejects_a_different_major_version() {
        assert!(!is_compatible(&v(1, 0), &v(2, 0)));
    }
}
