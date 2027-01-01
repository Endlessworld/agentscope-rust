//! Parsed OpenSandbox control-plane endpoint.
//!
//! Mirrors the Java `OpenSandboxEndpoint` record: a strict `http`/`https` base URL with no
//! path (other than `/`), no query and no fragment, split into `protocol` (lowercase scheme)
//! and `domain` (`host[:port]`).

use agentscope_extensions_sandbox::{SandboxExtensionError, SandboxResult};

/// Parsed control-plane endpoint: lowercase scheme + `host[:port]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSandboxEndpoint {
    /// Lowercase scheme (`http` or `https`).
    pub protocol: String,
    /// Authority without scheme (`host` or `host:port`).
    pub domain: String,
}

impl OpenSandboxEndpoint {
    /// Parses and validates an endpoint value (Java `OpenSandboxEndpoint.parse`).
    ///
    /// A value without a scheme is prefixed with `http://`. The scheme must be `http` or
    /// `https`, a host must be present, and the URL must not carry a path (other than `/`),
    /// a query or a fragment.
    pub fn parse(value: &str) -> SandboxResult<Self> {
        let raw = value.trim();
        if raw.is_empty() {
            return Err(SandboxExtensionError::Configuration(
                "endpoint must not be blank".to_string(),
            ));
        }
        let invalid = || {
            SandboxExtensionError::Configuration(format!("Invalid OpenSandbox endpoint: {value}"))
        };
        let candidate = if raw.contains("://") {
            raw.to_string()
        } else {
            format!("http://{raw}")
        };
        let url = reqwest::Url::parse(&candidate).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid());
        }
        let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
            return Err(invalid());
        };
        if !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid());
        }
        let domain = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        Ok(Self {
            protocol: url.scheme().to_string(),
            domain,
        })
    }

    /// Rebuilds the base URL (`scheme://host[:port]`) used for control-plane requests.
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.protocol, self.domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_host_with_default_http_scheme() {
        let parsed = OpenSandboxEndpoint::parse("localhost:8080").unwrap();
        assert_eq!(parsed.protocol, "http");
        assert_eq!(parsed.domain, "localhost:8080");
        assert_eq!(parsed.base_url(), "http://localhost:8080");
    }

    #[test]
    fn parses_https_url_and_trims_whitespace() {
        let parsed = OpenSandboxEndpoint::parse("  HTTPS://Sandbox.Example.com:8443/ ").unwrap();
        assert_eq!(parsed.protocol, "https");
        assert_eq!(parsed.domain, "sandbox.example.com:8443");
        assert_eq!(parsed.base_url(), "https://sandbox.example.com:8443");
    }

    #[test]
    fn keeps_ipv6_host_bracketed() {
        let parsed = OpenSandboxEndpoint::parse("http://[::1]:8080").unwrap();
        assert_eq!(parsed.domain, "[::1]:8080");
    }

    #[test]
    fn rejects_blank_endpoint() {
        let err = OpenSandboxEndpoint::parse("   ").unwrap_err();
        assert!(err.to_string().contains("endpoint must not be blank"));
    }

    #[test]
    fn rejects_non_http_schemes_path_query_fragment() {
        for value in [
            "ftp://example.com",
            "http://example.com/prefix",
            "http://example.com/?a=1",
            "http://example.com/#frag",
            "http://",
        ] {
            let err = OpenSandboxEndpoint::parse(value).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("Invalid OpenSandbox endpoint: {value}")),
                "unexpected error for {value}: {err}"
            );
        }
    }
}
