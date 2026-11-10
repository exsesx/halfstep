use std::fmt;

use objc2_foundation::NSProcessInfo;

/// The running macOS release and its build, as About This Mac names them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemVersion {
    /// Such as `26.2`, or `15.7.1` when there is a patch release.
    pub version: String,
    /// Such as `25C56`, when macOS reports one.
    pub build: Option<String>,
}

impl fmt::Display for SystemVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "macOS {}", self.version)?;
        if let Some(build) = &self.build {
            write!(formatter, " ({build})")?;
        }

        Ok(())
    }
}

/// Reads the running macOS version from `NSProcessInfo`. Safe on any thread.
pub fn system_version() -> SystemVersion {
    let info = NSProcessInfo::processInfo();
    let version = info.operatingSystemVersion();
    let version = match version.patchVersion {
        0 => format!("{}.{}", version.majorVersion, version.minorVersion),
        patch => format!("{}.{}.{patch}", version.majorVersion, version.minorVersion),
    };
    let build = build_number(&info.operatingSystemVersionString().to_string()).map(str::to_owned);

    SystemVersion { version, build }
}

/// The processor family this build runs on: "Apple Silicon" or "Intel".
pub fn architecture() -> &'static str {
    architecture_name(std::env::consts::ARCH)
}

fn architecture_name(arch: &'static str) -> &'static str {
    match arch {
        "aarch64" => "Apple Silicon",
        "x86_64" => "Intel",
        other => other,
    }
}

/// The build in a version string such as `Version 26.2 (Build 25C56)`. Apple
/// documents that string as human-readable only, so anything else yields `None`.
fn build_number(version_string: &str) -> Option<&str> {
    let (_, rest) = version_string.split_once("(Build ")?;
    let (build, _) = rest.split_once(')')?;

    (!build.is_empty()).then_some(build)
}

#[cfg(test)]
mod tests {
    use super::{SystemVersion, architecture_name, build_number};

    #[test]
    fn the_build_comes_from_the_version_string() {
        assert_eq!(build_number("Version 26.2 (Build 25C56)"), Some("25C56"));
        assert_eq!(
            build_number("Version 15.7.1 (Build 24G231)"),
            Some("24G231")
        );

        assert_eq!(build_number("Version 26.2"), None);
        assert_eq!(build_number("Version 26.2 (Build )"), None);
    }

    #[test]
    fn a_version_reads_like_about_this_mac() {
        let with_build = SystemVersion {
            version: "26.2".to_owned(),
            build: Some("25C56".to_owned()),
        };
        let without_build = SystemVersion {
            version: "15.7.1".to_owned(),
            build: None,
        };

        assert_eq!(with_build.to_string(), "macOS 26.2 (25C56)");
        assert_eq!(without_build.to_string(), "macOS 15.7.1");
    }

    #[test]
    fn architectures_use_their_marketing_names() {
        assert_eq!(architecture_name("aarch64"), "Apple Silicon");
        assert_eq!(architecture_name("x86_64"), "Intel");
        assert_eq!(architecture_name("riscv64"), "riscv64");
    }

    #[test]
    fn the_running_system_has_a_version() {
        let version = super::system_version();

        assert!(version.version.split('.').count() >= 2, "{version:?}");
    }
}
