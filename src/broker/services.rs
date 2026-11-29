//! Catalog of known services for `secret_fetch`.
//!
//! `[secrets."<ref>"] service = "<id>"` takes the hosts, methods, paths and
//! credential placement from here, so a user never writes domains for these
//! services. Ids are stable: the OAuth data of the same service lives under
//! the same id in `connections::providers`.

/// How a service expects its credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inject {
    /// `Authorization: Bearer <value>`.
    Bearer,
    /// `<name>: <prefix><value>`.
    Header {
        name: &'static str,
        prefix: &'static str,
    },
    /// `Authorization: Bearer <value>`, except that values starting with one
    /// of `raw_prefixes` go as `Authorization: <value>` (Linear personal keys).
    BearerUnlessPrefixed {
        raw_prefixes: &'static [&'static str],
    },
}

/// One known service.
#[derive(Debug, Clone, Copy)]
pub struct Service {
    /// Stable id, used in `muster.toml` and shared with OAuth connections.
    pub id: &'static str,
    /// Human name for messages and the panel.
    pub name: &'static str,
    /// Allowed hosts (exact or `*.domain`), HTTPS on port 443.
    pub hosts: &'static [&'static str],
    /// Allowed path patterns; empty = any path.
    pub paths: &'static [&'static str],
    pub inject: Inject,
}

/// Every service Muster knows, sorted by id.
pub static SERVICES: &[Service] = &[
    Service {
        id: "anthropic",
        name: "Anthropic API",
        hosts: &["api.anthropic.com"],
        paths: &[],
        inject: Inject::Header {
            name: "x-api-key",
            prefix: "",
        },
    },
    Service {
        id: "cloudflare",
        name: "Cloudflare API",
        hosts: &["api.cloudflare.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "github",
        name: "GitHub",
        hosts: &["api.github.com", "uploads.github.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "gitlab",
        name: "GitLab.com",
        hosts: &["gitlab.com"],
        paths: &["/api/**"],
        inject: Inject::Bearer,
    },
    Service {
        id: "google",
        name: "Google APIs",
        hosts: &["*.googleapis.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "linear",
        name: "Linear",
        hosts: &["api.linear.app"],
        paths: &[],
        inject: Inject::BearerUnlessPrefixed {
            raw_prefixes: &["lin_api_"],
        },
    },
    Service {
        id: "notion",
        name: "Notion",
        hosts: &["api.notion.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "openai",
        name: "OpenAI API",
        hosts: &["api.openai.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "resend",
        name: "Resend",
        hosts: &["api.resend.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "sentry",
        name: "Sentry",
        hosts: &["sentry.io", "*.sentry.io"],
        paths: &["/api/**"],
        inject: Inject::Bearer,
    },
    Service {
        id: "slack",
        name: "Slack Web API",
        hosts: &["slack.com"],
        paths: &["/api/*"],
        inject: Inject::Bearer,
    },
    Service {
        id: "stripe",
        name: "Stripe",
        hosts: &["api.stripe.com", "files.stripe.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "vercel",
        name: "Vercel",
        hosts: &["api.vercel.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
    Service {
        id: "workos",
        name: "WorkOS",
        hosts: &["api.workos.com"],
        paths: &[],
        inject: Inject::Bearer,
    },
];

/// The service with this id.
pub fn find(id: &str) -> Option<&'static Service> {
    SERVICES.iter().find(|s| s.id == id)
}

/// Known ids, comma separated, for messages.
pub fn known_ids() -> String {
    SERVICES.iter().map(|s| s.id).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_sorted_and_cover_the_contract_minimum() {
        let ids: Vec<&str> = SERVICES.iter().map(|s| s.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(ids, sorted);
        for id in [
            "github",
            "google",
            "slack",
            "linear",
            "notion",
            "openai",
            "anthropic",
            "stripe",
            "workos",
        ] {
            assert!(find(id).is_some(), "{id}");
        }
        for service in SERVICES {
            assert!(!service.hosts.is_empty(), "{}", service.id);
            for host in service.hosts {
                crate::broker::rule::validate_host_pattern(host).unwrap();
            }
        }
    }
}
