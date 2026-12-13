//! A gateway open to the public: the rules shakespeare-deploy adds to npanel.
//!
//! With `public_registration` on, a stranger who signs a request is enrolled
//! on the spot as a **public** account, so an app deploying on someone's
//! behalf never has to explain that npanel exists. A public account can hold
//! sites and nothing else.
//!
//! The line it sits behind is drawn in the API by allow-list, not by
//! exception: the extractor every handler takes, `AuthUser`, refuses a public
//! account, and only the handlers that take `Member` admit one (`src/api.rs`).
//! A route added upstream is closed to strangers until someone decides it
//! shouldn't be. What they're allowed is what holding a site on a shared
//! domain needs — adding, repointing, renaming and deleting their own hosts,
//! and looking at how their deploys went — and nothing that speaks for the
//! domain or costs the gateway more than serving does: NIP-05 names,
//! `window.ENV`, analytics, error tracking, link previews, grants, tunnels.
//!
//! Their names are narrower too (see [`parse_public_hostname`]), and creating
//! hosts is metered (see [`Limits`]). None of it is sybil resistance — a
//! keypair costs nothing — and it isn't meant to be: it bounds the careless
//! and the accidental, and leaves an audit entry per account and per site for
//! a takedown to work from.

use parking_lot::Mutex;

use crate::hostname::{matches_suffix, parse_hostname};
use crate::rate_limit::{RateLimit, RateLimiter};

const HOUR_MS: f64 = 60.0 * 60.0 * 1000.0;

/// Parse a hostname a public account asked for.
///
/// Stricter than [`parse_hostname`], and deliberately a separate parser: staff
/// typing a domain and a stranger claiming a name are different acts. Three
/// rules on top of the ordinary ones:
///
/// - **Exactly one label under an allowed suffix.** A wildcard certificate
///   covers one level, so `a.b.example.com` would be a certificate error
///   rather than a site. A suffix test admits any depth.
/// - **Never the suffix itself**, which a suffix test also admits, and which
///   would let the first caller take the name everyone else's sits under.
/// - **Not a reserved label**, for the names that belong to running the domain.
pub fn parse_public_hostname(input: &str, allowed_suffixes: &[String], reserved: &[String]) -> Result<String, String> {
    if allowed_suffixes.is_empty() {
        return Err("This gateway isn't accepting new names right now.".into());
    }
    let hostname = parse_hostname(input, allowed_suffixes)?;

    let suffix = allowed_suffixes.iter().find(|suffix| matches_suffix(&hostname, suffix));
    let label = match suffix {
        Some(suffix) if hostname.len() > suffix.len() => &hostname[..hostname.len() - suffix.len() - 1],
        _ => return Err(format!("Choose a name under {}, like mysite.{}.", allowed_suffixes.join(" or "), allowed_suffixes[0])),
    };
    if let Some((_, last)) = label.rsplit_once('.') {
        let suffix = &hostname[label.len() + 1..];
        return Err(format!("Names can only be one level deep: {last}.{suffix}, not {hostname}."));
    }
    if reserved.iter().any(|name| name == label) {
        return Err(format!("{label} is reserved. Choose another name."));
    }
    Ok(hostname)
}

/// One entry of `reserved_labels`: a single DNS label, lowercased. An
/// underscore is allowed, since the names worth reserving include `_dmarc`.
pub fn reserved_label(input: &str) -> Result<String, String> {
    let label = input.to_ascii_lowercase();
    let valid = !label.is_empty()
        && label.len() <= 63
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !label.starts_with('-')
        && !label.ends_with('-');
    if valid {
        Ok(label)
    } else {
        Err(format!("{input} isn't a single name. Reserve one label at a time, like www."))
    }
}

/// The hourly budgets strangers spend from.
///
/// The global ones are limiters of their own rather than a key in a shared
/// one, so a flood of per-pubkey keys can't evict them and reset the budget.
pub struct Limits {
    registrations: Mutex<RateLimiter>,
    hosts_by_pubkey: Mutex<RateLimiter>,
    hosts_total: Mutex<RateLimiter>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            registrations: Mutex::new(RateLimiter::new(1)),
            hosts_by_pubkey: Mutex::new(RateLimiter::new(10_000)),
            hosts_total: Mutex::new(RateLimiter::new(1)),
        }
    }
}

/// Which budget ran out.
#[derive(Debug, PartialEq)]
pub enum Throttled {
    Pubkey,
    Total,
}

impl Limits {
    /// Spend one account from the hourly budget, or `false` when it's spent.
    /// Global and with no per-pubkey companion: the pubkey is new by
    /// definition, and another costs a keypair.
    pub fn register(&self, per_hour: i64) -> bool {
        self.registrations.lock().take("", hourly(per_hour))
    }

    /// Spend one new host from this account's budget and everyone's. An
    /// account already over its own limit doesn't also spend from the shared
    /// one, or it could use up everybody else's.
    pub fn create_host(&self, pubkey: &str, per_pubkey: i64, total: i64) -> Result<(), Throttled> {
        if !self.hosts_by_pubkey.lock().take(pubkey, hourly(per_pubkey)) {
            return Err(Throttled::Pubkey);
        }
        if !self.hosts_total.lock().take("", hourly(total)) {
            return Err(Throttled::Total);
        }
        Ok(())
    }
}

fn hourly(per_hour: i64) -> RateLimit {
    RateLimit { capacity: per_hour.max(1) as f64, interval_ms: HOUR_MS }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_name_is_one_label_under_a_shared_domain() {
        let suffixes = vec!["shakespeare.wtf".to_string(), "shakespeare.to".to_string()];
        let reserved = vec!["www".to_string(), "_dmarc".to_string()];
        let parse = |input: &str| parse_public_hostname(input, &suffixes, &reserved);

        assert_eq!(parse("MySite.Shakespeare.wtf.").as_deref(), Ok("mysite.shakespeare.wtf"));
        assert_eq!(parse("blog.shakespeare.to").as_deref(), Ok("blog.shakespeare.to"));
        assert_eq!(parse("shakespeare.wtf").unwrap_err(), "Choose a name under shakespeare.wtf or shakespeare.to, like mysite.shakespeare.wtf.");
        assert_eq!(parse("a.b.shakespeare.wtf").unwrap_err(), "Names can only be one level deep: b.shakespeare.wtf, not a.b.shakespeare.wtf.");
        assert_eq!(parse("www.shakespeare.wtf").unwrap_err(), "www is reserved. Choose another name.");
        assert!(parse("example.com").unwrap_err().contains("outside the domains"));
        assert!(parse("xshakespeare.wtf").is_err(), "a suffix is matched on a label boundary");
        assert_eq!(
            parse_public_hostname("mysite.example.com", &[], &reserved).unwrap_err(),
            "This gateway isn't accepting new names right now.",
            "with no suffixes, which means any domain, strangers get none"
        );
    }

    #[test]
    fn reserved_names_are_single_labels() {
        assert_eq!(reserved_label("WWW").as_deref(), Ok("www"));
        assert_eq!(reserved_label("_dmarc").as_deref(), Ok("_dmarc"));
        assert!(reserved_label("a.b").is_err());
        assert!(reserved_label("").is_err());
        assert!(reserved_label("-x").is_err());
    }

    #[test]
    fn an_account_over_its_own_limit_leaves_everyone_elses_alone() {
        let limits = Limits::default();
        assert_eq!(limits.create_host("alice", 2, 3), Ok(()));
        assert_eq!(limits.create_host("alice", 2, 3), Ok(()));
        assert_eq!(limits.create_host("alice", 2, 3), Err(Throttled::Pubkey));
        assert_eq!(limits.create_host("alice", 2, 3), Err(Throttled::Pubkey));
        assert_eq!(limits.create_host("bob", 2, 3), Ok(()), "alice's refusals spent nothing of the total");
        assert_eq!(limits.create_host("carol", 2, 3), Err(Throttled::Total));

        assert!(limits.register(1));
        assert!(!limits.register(1));
    }
}
