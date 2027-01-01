//! The one provisioning slot is replaced offline, before platform signing.
//! Never resolve provider addresses from launch arguments, links or sidecars.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

const SIZE: usize = 8192;
#[used]
static mut SLOT: [u8; SIZE] = {
    let tag = *b"PROCTORING-INSTALLATION-V1:";
    let mut bytes = [0; SIZE];
    let mut i = 0;
    while i < tag.len() {
        bytes[i] = tag[i];
        i += 1;
    }
    bytes
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installation {
    schema_version: u32,
    installation_id: String,
    pub display_name: String,
    pub api_base: String,
    pub issuer: String,
    pub client_id: String,
    pub audience: String,
    pub claim_path: String,
    #[cfg(target_os = "linux")]
    #[serde(default)]
    pub managed_linux: bool,
    // Keep validating the shared profile's boolean on non-Linux hosts.
    #[cfg(not(target_os = "linux"))]
    #[serde(default, rename = "managed_linux")]
    _managed_linux: bool,
}

fn valid_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    value.len() <= 2048
        && url.host_str().is_some_and(|host| {
            host.split('.').all(|s| {
                (1..=63).contains(&s.len())
                    && !s.starts_with('-')
                    && !s.ends_with('-')
                    && s.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            }) && !host
                .rsplit('.')
                .next()
                .unwrap_or("")
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        && url.port() != Some(0)
        && url
            .path()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._~-".contains(&b))
        && url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
        && !value.contains(['@', '\\', '%'])
        && value.is_ascii()
        && (url.as_str() == value || (url.path() == "/" && url.as_str() == format!("{value}/")))
}

impl Installation {
    fn valid(&self) -> bool {
        let id = &self.installation_id;
        self.schema_version == 1
            && (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !id.starts_with('-')
            && !id.ends_with('-')
            && valid_url(&self.api_base)
            && self.api_base.ends_with("/v1")
            && valid_url(&self.issuer)
            && [&self.client_id, &self.audience]
                .iter()
                .all(|v| (1..=256).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic()))
            && (1..=256).contains(&self.claim_path.len())
            && self.claim_path.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            })
            && (1..=80).contains(&self.display_name.chars().count())
            && self.display_name.trim() == self.display_name
            && !self.display_name.chars().any(|c| {
                c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
    }

    pub fn namespace(&self) -> String {
        let mut hash = Sha256::new();
        for part in [
            &self.installation_id,
            &self.api_base,
            &self.issuer,
            &self.client_id,
            &self.audience,
            &self.claim_path,
        ] {
            hash.update(part);
            hash.update([0]);
        }
        if machine_mode() {
            hash.update(b"managed-recorder-v1");
        }
        hex::encode(hash.finalize())
    }
}

fn decode(bytes: &[u8]) -> Result<Option<(Installation, String)>, ()> {
    let payload = bytes
        .strip_prefix(b"PROCTORING-INSTALLATION-V1:")
        .ok_or(())?;
    if payload.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    let (digest, data) = payload.split_at(32);
    let end = data.iter().position(|b| *b == 0).ok_or(())?;
    if data[end..].iter().any(|b| *b != 0) || &Sha256::digest(&data[..end])[..] != digest {
        return Err(());
    }
    let parsed: Installation = serde_json::from_slice(&data[..end]).map_err(|_| ())?;
    if !parsed.valid() {
        return Err(());
    }
    Ok(Some((parsed, hex::encode(digest))))
}

fn loaded() -> &'static Result<Option<(Installation, String)>, ()> {
    static CACHE: OnceLock<Result<Option<(Installation, String)>, ()>> = OnceLock::new();
    CACHE.get_or_init(|| {
        // SAFETY: only the offline repacker writes this slot. Volatile prevents
        // constant folding the original unconfigured bytes during LTO.
        let bytes = unsafe { std::ptr::read_volatile(std::ptr::addr_of!(SLOT)) };
        decode(&bytes)
    })
}
pub fn get() -> Option<&'static Installation> {
    loaded().as_ref().ok()?.as_ref().map(|v| &v.0)
}
pub fn machine_mode() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("PROCTORING_MACHINE_MODE").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub fn startup() {
    if loaded().is_err() {
        eprintln!("Invalid installation configuration");
        std::process::exit(78)
    }
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--machine-profile")) {
        let Some(config) = get().filter(|config| config.managed_linux) else {
            std::process::exit(78)
        };
        println!(
            "{}",
            serde_json::json!({"version":env!("CARGO_PKG_VERSION"),"installation_id":config.installation_id,"api_base":config.api_base})
        );
        std::process::exit(0);
    }
    if let Some(expected) = std::env::args_os()
        .nth(1)
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.strip_prefix("--check-installation=").map(str::to_owned))
    {
        let actual = loaded()
            .as_ref()
            .ok()
            .and_then(|v| v.as_ref())
            .map_or("unconfigured", |v| v.1.as_str());
        std::process::exit(if actual == expected { 0 } else { 78 })
    }
}
macro_rules! setting {
    ($fn:ident,$key:literal) => {
        pub fn $fn() -> Option<&'static str> {
            #[cfg(feature = "ci-installed-qualification")]
            if get().is_none() {
                return option_env!($key);
            }
            get().map(|c| c.$fn.as_str())
        }
    };
}
setting!(issuer, "PROCTORING_OIDC_ISSUER");
setting!(client_id, "PROCTORING_OIDC_CLIENT_ID");
setting!(audience, "PROCTORING_OIDC_AUDIENCE");
setting!(claim_path, "OIDC_PROCTORING_CLAIM_PATH");
setting!(api_base, "PROCTORING_API_BASE");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_linux_must_be_boolean_on_all_platforms() {
        let mut profile: serde_json::Value =
            serde_json::from_str(include_str!("../installation/alpha.json")).unwrap();
        profile["managed_linux"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Installation>(profile.clone()).is_ok());
        profile["managed_linux"] = serde_json::json!("true");
        assert!(serde_json::from_value::<Installation>(profile).is_err());
    }

    #[test]
    fn installation_is_closed_and_scoped() {
        let a: Installation =
            serde_json::from_str(include_str!("../installation/alpha.json")).unwrap();
        let b: Installation =
            serde_json::from_str(include_str!("../installation/beta.json")).unwrap();
        assert!(a.valid() && b.valid());
        assert_ne!(a.namespace(), b.namespace());
        for u in [
            "https://user@domain.test",
            "http://issuer.test",
            "https://id.test/?a",
            "https://i.test/#x",
            "https://id.test/../a",
            "https://id.test/%2f",
        ] {
            assert!(!valid_url(u));
        }
    }
}
