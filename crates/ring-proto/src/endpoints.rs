//! Every teamofsilicons.com address the Rust programs use: ring-server, the `ring` CLI and the
//! Linux app. Nothing else in the workspace spells one out, apart from docs and tests.
//!
//! An app has two addresses. `<app>.teamofsilicons.com` is its pages, which a person opens.
//! `backend.<app>.teamofsilicons.com` is its server, which programs call.
//!
//! Each address can be changed without a new build. The first of these that is set wins: a
//! command-line flag, the environment, a saved setting, the default here.

/// One address: the environment variable that changes it, and the address when nothing does.
#[derive(Clone, Copy, Debug)]
pub struct Endpoint {
    pub env: &'static str,
    pub default: &'static str,
}

/// Ring's server. ring-server reads its own address from the same variable.
pub const RING_BACKEND: Endpoint = Endpoint {
    env: "SILICON_RING_BACKEND_URL",
    default: "https://backend.ring.teamofsilicons.com",
};

/// Ring's pages.
pub const RING_PAGES: Endpoint = Endpoint {
    env: "SILICON_RING_URL",
    default: "https://ring.teamofsilicons.com",
};

/// Silicon Accounts' server.
pub const ACCOUNTS_BACKEND: Endpoint = Endpoint {
    env: "SILICON_ACCOUNTS_BACKEND_URL",
    default: "https://backend.accounts.teamofsilicons.com",
};

/// Silicon Accounts' pages, where people sign in. ring-server learns them from the Accounts
/// backend; this is only for when that cannot be asked.
pub const ACCOUNTS_PAGES: Endpoint = Endpoint {
    env: "SILICON_ACCOUNTS_URL",
    default: "https://accounts.teamofsilicons.com",
};

/// Ting's server.
pub const TING_BACKEND: Endpoint = Endpoint {
    env: "SILICON_TING_BACKEND_URL",
    default: "https://backend.ting.teamofsilicons.com",
};

/// Silicon Apps' pages.
pub const APPS_PAGES: Endpoint = Endpoint {
    env: "SILICON_APPS_URL",
    default: "https://apps.teamofsilicons.com",
};

impl Endpoint {
    /// The address the environment names. Empty means not set.
    pub fn in_env(&self) -> Option<String> {
        set(std::env::var(self.env).ok().as_deref())
    }

    /// The first of the flag, the environment, the saved setting and the default.
    pub fn choose(&self, flag: Option<&str>, saved: Option<&str>) -> String {
        set(flag)
            .or_else(|| self.in_env())
            .or_else(|| set(saved))
            .unwrap_or_else(|| self.default.to_string())
    }
}

fn set(value: Option<&str>) -> Option<String> {
    let value = value?.trim().trim_end_matches('/');
    (!value.is_empty()).then(|| value.to_string())
}

/// `https`, or plain `http` to this computer: the only places a sign-in may be sent. `scheme` and
/// `host` are the parts of a parsed URL.
pub fn is_safe(scheme: &str, host: &str) -> bool {
    match scheme {
        "https" | "wss" => true,
        "http" | "ws" => is_this_computer(host),
        _ => false,
    }
}

/// Loopback addresses, `localhost` and names under it.
pub fn is_this_computer(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    let host = host.to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: Endpoint = Endpoint {
        env: "RING_TEST_ENDPOINT_THAT_IS_NEVER_SET",
        default: "https://default.example",
    };

    #[test]
    fn a_flag_wins_over_a_saved_setting() {
        let (flag, saved) = (Some("https://flag.example/"), Some("https://saved.example"));
        assert_eq!(TEST.choose(flag, saved), "https://flag.example");
        assert_eq!(TEST.choose(None, saved), "https://saved.example");
        assert_eq!(TEST.choose(Some(" "), None), "https://default.example");
    }

    #[test]
    fn only_https_except_to_this_computer() {
        for host in ["localhost", "ring.localhost", "127.0.0.1", "[::1]"] {
            assert!(is_safe("http", host), "{host}");
        }
        for host in [
            "192.168.1.9",
            "ring.example",
            "localhost.example",
            "10.0.0.1",
        ] {
            assert!(!is_safe("http", host), "{host}");
            assert!(is_safe("https", host), "{host}");
        }
        assert!(!is_safe("ftp", "localhost"));
    }

    /// Pages on `<app>`, servers on `backend.<app>`.
    #[test]
    fn defaults_follow_the_address_rule() {
        for (endpoint, backend) in [
            (RING_BACKEND, true),
            (ACCOUNTS_BACKEND, true),
            (TING_BACKEND, true),
            (RING_PAGES, false),
            (ACCOUNTS_PAGES, false),
            (APPS_PAGES, false),
        ] {
            assert_eq!(endpoint.default.starts_with("https://backend."), backend);
            assert_eq!(endpoint.env.ends_with("_BACKEND_URL"), backend);
        }
    }
}
