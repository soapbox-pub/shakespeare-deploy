//! The rows npanel reads back, and the column lists that select them.

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::Row;
use serde::Serialize;

use crate::nsite_address::NsiteAddress;

/// A hostname mapped to a site, and every switch that shapes how it is served.
#[derive(Clone, Debug)]
pub struct Host {
    pub id: i64,
    /// Lowercased hostname, eg `docs.example.com`.
    pub hostname: String,
    /// Hex pubkey of the nsite author.
    pub pubkey: String,
    /// 15128 (root site) or 35128 (named site).
    pub kind: i64,
    /// `d` tag for named sites, empty string for root sites.
    pub identifier: String,
    /// Event id to serve, or null to always serve the newest ready version.
    pub pinned_event_id: Option<String>,
    pub enabled: bool,
    pub hidden: bool,
    pub redirect_www: bool,
    pub spa: bool,
    pub csp: bool,
    pub seo: bool,
    pub merge_deployments: bool,
    pub analytics: bool,
    /// Whether, while counting, visits are reported by the tracker the build
    /// adds to every page, rather than counted by the server as pages load.
    pub analytics_script: bool,
    /// Whether crawlers get a preview of the Nostr event a page's path names.
    pub link_previews: bool,
    /// Whether its pages report the errors they throw.
    pub errors: bool,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub const HOST_COLUMNS: &str = "hosts.id, hosts.hostname, hosts.pubkey, hosts.kind, hosts.identifier, \
    hosts.pinned_event_id, hosts.enabled, hosts.hidden, hosts.redirect_www, hosts.spa, hosts.csp, hosts.seo, \
    hosts.merge_deployments, hosts.analytics, hosts.analytics_script, hosts.link_previews, hosts.errors, hosts.created_by, hosts.created_at, hosts.updated_at";

/// How many columns [`HOST_COLUMNS`] selects, for a query that selects more
/// after them.
pub const HOST_COLUMN_COUNT: usize = 20;

impl Host {
    pub fn from_row(row: &Row) -> rusqlite::Result<Host> {
        Ok(Host {
            id: row.get(0)?,
            hostname: row.get(1)?,
            pubkey: row.get(2)?,
            kind: row.get(3)?,
            identifier: row.get(4)?,
            pinned_event_id: row.get(5)?,
            enabled: row.get(6)?,
            hidden: row.get(7)?,
            redirect_www: row.get(8)?,
            spa: row.get(9)?,
            csp: row.get(10)?,
            seo: row.get(11)?,
            merge_deployments: row.get(12)?,
            analytics: row.get(13)?,
            analytics_script: row.get(14)?,
            link_previews: row.get(15)?,
            errors: row.get(16)?,
            created_by: row.get(17)?,
            created_at: row.get(18)?,
            updated_at: row.get(19)?,
        })
    }

    pub fn address(&self) -> NsiteAddress {
        NsiteAddress { pubkey: self.pubkey.clone(), kind: self.kind, identifier: self.identifier.clone() }
    }
}

/// A hostname served by an agent on someone's own machine, through a tunnel
/// it keeps open to npanel. Its hostname shares one namespace with hosts'.
#[derive(Clone, Debug)]
pub struct Tunnel {
    pub id: i64,
    pub hostname: String,
    /// Hex pubkey of the agent's key, which it signs every request with.
    pub pubkey: String,
    /// What the agent was called when it was authorized: its machine's name.
    pub name: String,
    /// What the agent last said it forwards to. Its word, shown and nothing
    /// more: where an agent sends traffic is settled on its own machine.
    pub target: String,
    pub enabled: bool,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// When an agent last connected.
    pub connected_at: Option<i64>,
}

pub const TUNNEL_COLUMNS: &str = "id, hostname, pubkey, name, target, enabled, created_by, created_at, updated_at, connected_at";

impl Tunnel {
    pub fn from_row(row: &Row) -> rusqlite::Result<Tunnel> {
        Ok(Tunnel {
            id: row.get(0)?,
            hostname: row.get(1)?,
            pubkey: row.get(2)?,
            name: row.get(3)?,
            target: row.get(4)?,
            enabled: row.get(5)?,
            created_by: row.get(6)?,
            created_at: row.get(7)?,
            updated_at: row.get(8)?,
            connected_at: row.get(9)?,
        })
    }
}

/// Lifecycle of a single site version. A host only serves versions that
/// reached `ready`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployStatus {
    Pending,
    FetchingBlobs,
    Ready,
    Failed,
}

impl DeployStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DeployStatus::Pending => "pending",
            DeployStatus::FetchingBlobs => "fetching_blobs",
            DeployStatus::Ready => "ready",
            DeployStatus::Failed => "failed",
        }
    }
}

impl ToSql for DeployStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for DeployStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "pending" => Ok(DeployStatus::Pending),
            "fetching_blobs" => Ok(DeployStatus::FetchingBlobs),
            "ready" => Ok(DeployStatus::Ready),
            "failed" => Ok(DeployStatus::Failed),
            other => Err(FromSqlError::Other(format!("unknown deploy status {other}").into())),
        }
    }
}

/// What a user may do: admins everything, staff only the hosts granted them,
/// and a public account — one that enrolled itself, on a gateway open to the
/// public — only the few things about its own hosts that speak for nobody
/// else (see `src/public.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Staff,
    Public,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Staff => "staff",
            Role::Public => "public",
        }
    }
}

impl ToSql for Role {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.as_str().into())
    }
}

impl FromSql for Role {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "admin" => Ok(Role::Admin),
            "staff" => Ok(Role::Staff),
            "public" => Ok(Role::Public),
            other => Err(FromSqlError::Other(format!("unknown role {other}").into())),
        }
    }
}

/// Every manifest seen, verbatim, with its deploy status.
#[derive(Clone, Debug)]
pub struct SiteEvent {
    pub event_id: String,
    pub pubkey: String,
    pub kind: i64,
    pub identifier: String,
    /// `created_at` of the event itself, used to order versions.
    pub created_at: i64,
    /// Raw signed event JSON.
    pub event: String,
    pub status: DeployStatus,
    pub files_total: i64,
    pub files_ready: i64,
    /// Human-readable reason the deploy failed.
    pub error: Option<String>,
    pub fetched_at: i64,
    pub ready_at: Option<i64>,
}

pub const SITE_EVENT_COLUMNS: &str = "event_id, pubkey, kind, identifier, created_at, event, status, \
    files_total, files_ready, error, fetched_at, ready_at";

impl SiteEvent {
    /// When this version was last modified, as far as anyone downstream is
    /// told: its `created_at`, but never later than npanel saw it, since an
    /// author can date a manifest however they please.
    pub fn last_modified(&self) -> i64 {
        self.created_at.min(self.fetched_at).max(0)
    }

    pub fn from_row(row: &Row) -> rusqlite::Result<SiteEvent> {
        Ok(SiteEvent {
            event_id: row.get(0)?,
            pubkey: row.get(1)?,
            kind: row.get(2)?,
            identifier: row.get(3)?,
            created_at: row.get(4)?,
            event: row.get(5)?,
            status: row.get(6)?,
            files_total: row.get(7)?,
            files_ready: row.get(8)?,
            error: row.get(9)?,
            fetched_at: row.get(10)?,
            ready_at: row.get(11)?,
        })
    }

    pub fn address(&self) -> NsiteAddress {
        NsiteAddress { pubkey: self.pubkey.clone(), kind: self.kind, identifier: self.identifier.clone() }
    }
}

/// Which of a host's names a build answers for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuildKind {
    Clearnet,
    Onion,
}

impl BuildKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BuildKind::Clearnet => "clearnet",
            BuildKind::Onion => "onion",
        }
    }
}

/// The finished bundle a host serves: every path it answers, frozen. Only
/// the columns anything reads back; the rest are written for the dashboard's
/// sake and the record's.
#[derive(Clone, Debug)]
pub struct HostBuild {
    pub id: i64,
    /// The version it serves: the head of the chain it was built from.
    pub event_id: String,
    /// A hash of every input the build's output depends on.
    pub fingerprint: String,
    /// `Last-Modified` for its responses, in epoch seconds.
    pub last_modified: i64,
    /// The relays its site's `naddr` names, chosen when it was built.
    pub relays: Vec<String>,
}

pub const HOST_BUILD_COLUMNS: &str = "id, event_id, fingerprint, last_modified, relays";

impl HostBuild {
    pub fn from_row(row: &Row) -> rusqlite::Result<HostBuild> {
        Ok(HostBuild {
            id: row.get(0)?,
            event_id: row.get(1)?,
            fingerprint: row.get(2)?,
            last_modified: row.get(3)?,
            relays: crate::identifiers::parse_relay_list(&row.get::<_, String>(4)?),
        })
    }
}
