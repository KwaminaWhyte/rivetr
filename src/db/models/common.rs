//! Common types and utilities shared across models.

use serde::{Deserialize, Serialize};

/// Domain configuration for an application
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Domain {
    /// The domain name (e.g., "example.com")
    pub domain: String,
    /// Whether this is the primary domain for the app
    #[serde(default)]
    pub primary: bool,
    /// Whether to redirect www to non-www (or vice versa) — legacy field, kept for backward compat
    #[serde(default)]
    pub redirect_www: bool,
    /// WWW redirect mode: "both" (allow both), "to_www" (redirect non-www → www),
    /// "to_non_www" (redirect www → non-www). Overrides `redirect_www` when set.
    pub www_redirect_mode: Option<String>,
    /// Container port this domain routes to. `None` uses the app port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_port: Option<u16>,
    /// When false the proxy adds `X-Robots-Tag: noindex, nofollow` to responses.
    #[serde(default = "default_search_indexing")]
    pub search_indexing: bool,
    /// Status used for the www and primary redirects: "permanent" (301, default) or "temporary" (302).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_type: Option<String>,
    /// Send every request on this domain to the same path on the app's primary
    /// domain instead of serving it (a moved or alias domain). Ignored on the
    /// primary itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redirect_to_primary: bool,
}

fn default_search_indexing() -> bool {
    true
}

/// Per-domain proxy behaviour derived from a [`Domain`] entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainProxyOptions {
    /// Container port to route to instead of the app port.
    pub internal_port: Option<u16>,
    /// Add `X-Robots-Tag: noindex, nofollow` to responses.
    pub noindex: bool,
    /// Use 301 (true) or 302 (false) for the www and primary redirects.
    pub permanent_redirect: bool,
    /// Redirect every request to this host (the primary domain) instead of proxying.
    pub redirect_to: Option<String>,
}

impl Default for DomainProxyOptions {
    fn default() -> Self {
        Self {
            internal_port: None,
            noindex: false,
            permanent_redirect: true,
            redirect_to: None,
        }
    }
}

/// Proxy options for `host`, matching a configured domain or its www/non-www variant.
/// Hosts that match no entry (auto subdomain, legacy domain) get the defaults.
pub fn domain_proxy_options(domains: &[Domain], host: &str) -> DomainProxyOptions {
    let host = host.to_ascii_lowercase();
    let entry = domains
        .iter()
        .find(|d| d.domain.eq_ignore_ascii_case(&host))
        .or_else(|| {
            domains.iter().find(|d| {
                d.www_domain().eq_ignore_ascii_case(&host)
                    || d.non_www_domain().eq_ignore_ascii_case(&host)
            })
        });
    match entry {
        Some(d) => DomainProxyOptions {
            internal_port: d.internal_port.filter(|p| *p > 0),
            noindex: !d.search_indexing,
            permanent_redirect: d.redirect_type.as_deref() != Some("temporary"),
            redirect_to: if d.redirect_to_primary && !d.primary {
                domains
                    .iter()
                    .find(|p| p.primary)
                    .map(|p| p.domain.to_ascii_lowercase())
                    // never a redirect loop onto the host being served
                    .filter(|p| *p != host)
            } else {
                None
            },
        },
        None => DomainProxyOptions::default(),
    }
}

impl Domain {
    pub fn new(domain: String) -> Self {
        Self {
            domain,
            primary: false,
            redirect_www: false,
            www_redirect_mode: None,
            internal_port: None,
            search_indexing: true,
            redirect_type: None,
            redirect_to_primary: false,
        }
    }

    pub fn primary(domain: String) -> Self {
        Self {
            domain,
            primary: true,
            redirect_www: false,
            www_redirect_mode: None,
            internal_port: None,
            search_indexing: true,
            redirect_type: None,
            redirect_to_primary: false,
        }
    }

    /// Get the effective www redirect mode, normalizing legacy `redirect_www` flag.
    /// Returns "to_www", "to_non_www", or "both" (meaning no redirect — serve both variants).
    pub fn effective_www_redirect_mode(&self) -> &str {
        if let Some(ref mode) = self.www_redirect_mode {
            match mode.as_str() {
                "to_www" | "to_non_www" | "both" => return mode.as_str(),
                _ => {}
            }
        }
        // Fall back to legacy redirect_www: treat as "to_www" if non-www domain,
        // or "to_non_www" if www domain.
        if self.redirect_www {
            if self.domain.starts_with("www.") {
                "to_non_www"
            } else {
                "to_www"
            }
        } else {
            "both"
        }
    }

    /// Get the www variant of this domain
    pub fn www_domain(&self) -> String {
        if self.domain.starts_with("www.") {
            self.domain.clone()
        } else {
            format!("www.{}", self.domain)
        }
    }

    /// Get the non-www variant of this domain
    pub fn non_www_domain(&self) -> String {
        if self.domain.starts_with("www.") {
            self.domain
                .strip_prefix("www.")
                .unwrap_or(&self.domain)
                .to_string()
        } else {
            self.domain.clone()
        }
    }
}

/// Helper to parse domains JSON from database
pub fn parse_domains(json: Option<&str>) -> Vec<Domain> {
    json.and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

/// Helper to serialize domains to JSON for database
pub fn serialize_domains(domains: &[Domain]) -> Option<String> {
    if domains.is_empty() {
        None
    } else {
        serde_json::to_string(domains).ok()
    }
}

/// Port mapping configuration for containers
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortMapping {
    /// Host port to bind (0 for auto-assign)
    pub host_port: u16,
    /// Container port to expose
    pub container_port: u16,
    /// Protocol (tcp or udp)
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

fn default_protocol() -> String {
    "tcp".to_string()
}

impl PortMapping {
    pub fn new(host_port: u16, container_port: u16) -> Self {
        Self {
            host_port,
            container_port,
            protocol: default_protocol(),
        }
    }

    pub fn with_protocol(mut self, protocol: &str) -> Self {
        self.protocol = protocol.to_string();
        self
    }
}

/// Environment type for applications
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Environment {
    #[default]
    Development,
    Staging,
    Production,
}

impl std::fmt::Display for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Development => write!(f, "development"),
            Self::Staging => write!(f, "staging"),
            Self::Production => write!(f, "production"),
        }
    }
}

impl std::str::FromStr for Environment {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "development" | "dev" => Ok(Self::Development),
            "staging" | "stage" => Ok(Self::Staging),
            "production" | "prod" => Ok(Self::Production),
            _ => Err(format!("Unknown environment: {}", s)),
        }
    }
}

impl From<String> for Environment {
    fn from(s: String) -> Self {
        s.parse().unwrap_or_default()
    }
}

#[cfg(test)]
mod domain_option_tests {
    use super::*;

    #[test]
    fn old_domain_json_keeps_defaults() {
        let domains = parse_domains(Some(r#"[{"domain":"example.com","primary":true}]"#));
        assert!(domains[0].search_indexing);
        assert_eq!(domains[0].internal_port, None);
        assert_eq!(
            domain_proxy_options(&domains, "example.com"),
            DomainProxyOptions::default()
        );
    }

    #[test]
    fn options_apply_to_domain_and_its_www_variant() {
        let domains = parse_domains(Some(
            r#"[{"domain":"example.com","internal_port":9000,"search_indexing":false,"redirect_type":"temporary"}]"#,
        ));
        for host in ["example.com", "WWW.example.com"] {
            let o = domain_proxy_options(&domains, host);
            assert_eq!(o.internal_port, Some(9000));
            assert!(o.noindex);
            assert!(!o.permanent_redirect);
        }
        assert_eq!(
            domain_proxy_options(&domains, "other.com"),
            DomainProxyOptions::default()
        );
    }

    #[test]
    fn moved_domain_redirects_to_primary() {
        let domains = parse_domains(Some(
            r#"[{"domain":"old.example.org","redirect_to_primary":true},{"domain":"New.example.com","primary":true}]"#,
        ));
        for host in ["old.example.org", "www.old.example.org"] {
            assert_eq!(
                domain_proxy_options(&domains, host).redirect_to.as_deref(),
                Some("new.example.com")
            );
        }
        // the primary itself is served
        assert_eq!(
            domain_proxy_options(&domains, "new.example.com").redirect_to,
            None
        );
        // old JSON without the field keeps serving
        let plain = parse_domains(Some(
            r#"[{"domain":"old.example.org"},{"domain":"new.example.com","primary":true}]"#,
        ));
        assert_eq!(
            domain_proxy_options(&plain, "old.example.org").redirect_to,
            None
        );
    }

    #[test]
    fn primary_redirect_never_loops_or_dangles() {
        // flagged on the primary: ignored
        let on_primary = parse_domains(Some(
            r#"[{"domain":"a.com","primary":true,"redirect_to_primary":true}]"#,
        ));
        assert_eq!(domain_proxy_options(&on_primary, "a.com").redirect_to, None);
        // no primary configured: nowhere to go, keep serving
        let no_primary = parse_domains(Some(r#"[{"domain":"a.com","redirect_to_primary":true}]"#));
        assert_eq!(domain_proxy_options(&no_primary, "a.com").redirect_to, None);
        // unflagged field is not written back
        let d = Domain::new("a.com".into());
        assert!(!serde_json::to_string(&d)
            .unwrap()
            .contains("redirect_to_primary"));
    }

    #[test]
    fn backend_takes_the_primary_redirect() {
        let domains = parse_domains(Some(
            r#"[{"domain":"old.com","redirect_to_primary":true,"redirect_type":"temporary"},{"domain":"new.com","primary":true}]"#,
        ));
        let mut b = crate::proxy::Backend::new("c".into(), "127.0.0.1".into(), 3000);
        b.apply_domain_options(&domain_proxy_options(&domains, "old.com"), &[]);
        assert_eq!(b.www_redirect_target.as_deref(), Some("new.com"));
        assert!(!b.permanent_redirect);
        let mut served = crate::proxy::Backend::new("c".into(), "127.0.0.1".into(), 3000);
        served.apply_domain_options(&domain_proxy_options(&domains, "new.com"), &[]);
        assert_eq!(served.www_redirect_target, None);
    }
}
