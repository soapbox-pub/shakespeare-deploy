//! The API a gateway open to the public adds: enrolment, the extractor that
//! admits public accounts where they're allowed, the limits on what they
//! create, `/available`, and the claims routes. The rules themselves are in
//! `src/public.rs`.

use super::*;
use crate::nostr::Event;
use crate::public::{parse_public_hostname, Limits, Throttled};

/// The routes a public account may use, by method and the route as written.
///
/// Checked in `authenticate`, before any handler runs, because a handler that
/// takes no user at all — `/api/dns`, say — would otherwise answer anyone
/// signed in. The handlers named here take [`Member`] too, and the rest take
/// [`AuthUser`], which refuses public accounts: should the two ever disagree,
/// the route is closed rather than open.
const ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/me"),
    ("GET", "/api/address"),
    ("GET", "/api/hosts"),
    ("POST", "/api/hosts"),
    ("GET", "/api/hosts/{hostname}"),
    ("PATCH", "/api/hosts/{hostname}"),
    ("DELETE", "/api/hosts/{hostname}"),
    ("GET", "/api/hosts/{hostname}/versions"),
    ("GET", "/api/hosts/{hostname}/versions/{event_id}/log"),
    ("GET", "/api/hosts/{hostname}/files"),
    ("POST", "/api/hosts/{hostname}/sync"),
    ("GET", "/api/claims"),
    ("POST", "/api/claims/{hostname}"),
    ("DELETE", "/api/claims/{hostname}"),
];

/// Whether a public account may make this request.
pub(super) fn allowed(method: &Method, route: &str) -> bool {
    // A GET route answers HEAD too.
    let method = if method == Method::HEAD { "GET" } else { method.as_str() };
    ROUTES.iter().any(|(m, r)| *m == method && *r == route)
}

/// Any signed-in user, public accounts included. Taken only by the handlers a
/// public account may use; everything else takes [`AuthUser`], which refuses
/// them.
pub(super) struct Member(pub(super) AuthUser);

impl<S: Send + Sync> FromRequestParts<S> for Member {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, ApiError> {
        parts.extensions.get::<AuthUser>().cloned().map(Member).ok_or_else(|| ApiError::Internal(anyhow::anyhow!("no authenticated user")))
    }
}

/// Enrol a stranger who signed a request, on a gateway open to the public.
/// `None` when it isn't, or when too many accounts have been made lately.
pub(super) async fn register(deps: &Deps, limits: &Limits, pubkey: String) -> anyhow::Result<Option<AuthUser>> {
    let settings = deps.settings.get();
    if !settings.public_registration {
        return Ok(None);
    }
    if !limits.register(settings.registration_limit_total) {
        deps.log.warn("registration_throttled", fields! { "pubkey" => pubkey.as_str() });
        return Ok(None);
    }

    let user = deps
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO users (pubkey, role, added_by, created_at) VALUES (?, 'public', NULL, ?) ON CONFLICT (pubkey) DO NOTHING",
                params![pubkey, crate::util::now()],
            )?;
            // Read back rather than assumed: two first requests can race, and
            // an account that already existed keeps the role it was given.
            let user = tx.query_row("SELECT pubkey, role FROM users WHERE pubkey = ?", [&pubkey], |r| Ok(AuthUser { pubkey: r.get(0)?, role: r.get(1)? }))?;
            if inserted > 0 {
                audit(&tx, &pubkey, "user.register", Some(&pubkey), None, Some(&json!({ "role": user.role })))?;
            }
            tx.commit()?;
            Ok(user)
        })
        .await?;
    deps.log.info("user_registered", fields! { "pubkey" => user.pubkey.as_str() });
    Ok(Some(user))
}

/// The hostname this user may ask for: staff and admins anything under the
/// allowed domains, a public account one label under one of them.
pub(super) fn parse_for(user: &AuthUser, input: &str, settings: &SettingsValues) -> Result<String, ApiError> {
    match user.role {
        Role::Public => parse_public_hostname(input, &settings.allowed_host_suffixes, &settings.reserved_labels),
        Role::Admin | Role::Staff => parse_hostname(input, &settings.allowed_host_suffixes),
    }
    .map_err(bad)
}

/// Refuse a public account the switches that make the gateway do more than
/// serve its site: collecting analytics and error reports, and running its
/// preview script for crawlers.
pub(super) fn check_flags(user: &AuthUser, flags: &Flags) -> Result<(), ApiError> {
    let costly = [flags.analytics, flags.link_previews, flags.errors].contains(&Some(true));
    if user.role == Role::Public && costly {
        return Err(ApiError::Forbidden("Analytics, error tracking and link previews are for this gateway's own sites."));
    }
    Ok(())
}

/// Whether a public account may create another host, or why not. Only public
/// accounts are metered: the operator's own work doesn't compete with a
/// stranger's for the same budget. Claimed names don't count; they were
/// already that person's.
pub(super) async fn check_quota(deps: &Deps, limits: &Limits, user: &AuthUser) -> Result<(), ApiError> {
    if user.role != Role::Public {
        return Ok(());
    }
    let settings = deps.settings.get();
    let pubkey = user.pubkey.clone();
    let held: i64 = deps
        .db
        .call(move |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM hosts WHERE created_by = ?1 AND hostname NOT IN (SELECT hostname FROM legacy_claims WHERE claimed_by = ?1)",
                [&pubkey],
                |r| r.get(0),
            )?)
        })
        .await?;
    if held >= settings.public_host_quota {
        return Err(ApiError::Denied(format!(
            "You already have {} sites here, which is the limit. Delete one to add another.",
            settings.public_host_quota
        )));
    }
    if let Err(throttled) = limits.create_host(&user.pubkey, settings.public_host_limit_per_pubkey, settings.public_host_limit_total) {
        let scope = if throttled == Throttled::Pubkey { "pubkey" } else { "total" };
        deps.log.warn("host_create_throttled", fields! { "pubkey" => user.pubkey.as_str(), "scope" => scope });
        return Err(ApiError::TooMany("Too many new sites just now. Try again in a little while."));
    }
    Ok(())
}

/// Who a name is being held for, if anyone: a name carried over from the
/// service this gateway replaced, and not yet taken back.
pub(super) fn held_for(conn: &Connection, hostname: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT owner_pubkey FROM legacy_claims WHERE hostname = ? AND claimed_at IS NULL")?
        .query_row([hostname], |r| r.get(0))
        .optional()
}

/// The refusal for a name held for someone. Its owner is sent to the claims
/// routes, which keep it serving while it changes hands.
pub(super) fn held(hostname: &str, owner: &str, user: &AuthUser) -> ApiError {
    if owner == user.pubkey {
        ApiError::Conflict(format!("{hostname} is being held for you. Take it back rather than adding it, so it keeps serving while it changes hands."))
    } else {
        ApiError::Conflict(format!("{hostname} is being held for whoever published it before this gateway."))
    }
}

/// `GET /api/hosts/{hostname}/available`: whether a public account could
/// take a name, for an app about to offer it. Unauthenticated, since someone
/// choosing a name hasn't decided to make an account yet; a signature, if
/// there is one, only buys a better answer about the signer's own names.
pub(super) async fn available(State(deps): State<Deps>, headers: HeaderMap, uri: Uri, Path(input): Path<String>) -> ApiResult {
    let settings = deps.settings.get();
    let hostname = match parse_public_hostname(&input, &settings.allowed_host_suffixes, &settings.reserved_labels) {
        Ok(hostname) => hostname,
        Err(error) => return ok(json!({ "hostname": normalize_hostname(&input), "available": false, "reason": "invalid", "error": error })),
    };
    if hostname == deps.dashboard_host {
        return ok(json!({ "hostname": hostname, "available": false, "reason": "taken" }));
    }

    // Only looked at once the name is spoken for, so the common anonymous
    // question does no signature work. A bad token is the same as none.
    let path = uri.path_and_query().map_or(uri.path(), |pq| pq.as_str()).to_string();
    let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::to_string);
    let (name, dashboard_host) = (hostname.clone(), deps.dashboard_host.clone());
    let answer = deps
        .db
        .call(move |conn| {
            let host = load_host(conn, &name)?;
            let claim = held_for(conn, &name)?;
            if host.is_none() && claim.is_none() {
                return Ok(json!({ "hostname": name, "available": true }));
            }
            let signer = authorization
                .and_then(|header| verify_nip98(Some(&header), "GET", &path, b"", &dashboard_host, crate::util::now()).ok())
                .map(|event| event.pubkey);
            if let Some(signer) = signer {
                // Asked before the host is: almost every held name has one, the
                // archive serving it, and its owner holds no grant on it yet.
                // No account needed to be told — whoever a name is waiting for
                // has by definition not used this gateway.
                if claim.as_deref() == Some(signer.as_str()) {
                    return Ok(json!({ "hostname": name, "available": false, "reason": "waiting" }));
                }
                let user = conn
                    .prepare_cached("SELECT pubkey, role FROM users WHERE pubkey = ?")?
                    .query_row([&signer], |r| Ok(AuthUser { pubkey: r.get(0)?, role: r.get(1)? }))
                    .optional()?;
                if let (Some(host), Some(user)) = (&host, user) {
                    if can_access(conn, &user, host.id)? {
                        return Ok(json!({ "hostname": name, "available": true, "reason": "mine" }));
                    }
                }
            }
            // Whatever it is — a live site, an archived one, a claim — belongs
            // to whoever holds it to say.
            Ok(json!({ "hostname": name, "available": false, "reason": "taken" }))
        })
        .await?;
    ok(answer)
}

/// An nsite manifest, reduced to what makes the site: enough to publish the
/// same site again under another key, file for file.
fn manifest_json(version: &SiteEvent) -> Option<Value> {
    let event: Event = serde_json::from_str(&version.event).ok()?;
    Some(json!({ "kind": event.kind, "content": event.content, "tags": event.tags }))
}

/// `GET /api/claims`: the names held for the caller, and with `taken=1` the
/// ones they took back too; with `summary=1`, only how many of each. Only
/// ever the caller's own: nothing answers who holds what.
pub(super) async fn list_claims(State(deps): State<Deps>, Member(user): Member, Query(query): Query<HashMap<String, String>>) -> ApiResult {
    let yes = |key: &str| query.get(key).is_some_and(|v| ["1", "true", "yes"].contains(&v.to_ascii_lowercase().as_str()));
    let (summary, taken) = (yes("summary"), yes("taken"));
    let (pubkey, previews) = (user.pubkey.clone(), deps.previews.clone());

    let answer = deps
        .db
        .call(move |conn| {
            if summary {
                let (total, taken): (i64, i64) = conn.query_row(
                    "SELECT COUNT(*), COUNT(claimed_at) FROM legacy_claims WHERE owner_pubkey = ?",
                    [&pubkey],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                return Ok(json!({ "waiting": total - taken, "taken": taken }));
            }

            let claims: Vec<(String, String, Option<i64>)> = conn
                .prepare_cached(
                    "SELECT hostname, source, claimed_at FROM legacy_claims WHERE owner_pubkey = ?1 AND (?2 OR claimed_at IS NULL) ORDER BY hostname",
                )?
                .query_map(params![pubkey, taken], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;

            let mut views = Vec::with_capacity(claims.len());
            for (hostname, source, claimed_at) in claims {
                let claimed = claimed_at.is_some();
                let Some(host) = load_host(conn, &hostname)? else {
                    // A name whose site never made it across. Still theirs,
                    // and claiming it still works; there's just nothing to copy.
                    views.push(json!({
                        "hostname": hostname, "source": source, "live": false, "address": null, "mine": false,
                        "manifest": null, "claimed": claimed, "suggestedTitle": null, "suggestedDescription": null,
                    }));
                    continue;
                };
                let build = current_build(conn, host.id, BuildKind::Clearnet)?;
                let active = match &build {
                    Some(build) => site_event(conn, &build.event_id)?,
                    None => None,
                };
                let mine = host.pubkey == pubkey;
                // Only a name served out of someone else's key needs copying;
                // handing back a site's own tags would invite an app to
                // republish over one that is already current.
                let manifest = if mine { None } else { active.as_ref().and_then(manifest_json) };
                // A site being served has a preview read from its own pages,
                // which name it better than the archive did.
                let preview = previews.preview(conn, &host, build.as_ref())?;
                views.push(json!({
                    "hostname": hostname,
                    "source": source,
                    "live": true,
                    "address": format_nsite_address(&host.address()),
                    "mine": mine,
                    "manifest": manifest,
                    "claimed": claimed,
                    "suggestedTitle": preview.title,
                    "suggestedDescription": preview.description,
                }));
            }
            Ok(json!({ "claims": views }))
        })
        .await?;
    ok(answer)
}

/// The same answer whether a name was never claimable or is somebody else's,
/// so the claims routes can't be used to ask who owns what.
fn no_claim() -> ApiError {
    ApiError::NotFound("There is no name waiting for you at that address.".into())
}

/// `POST /api/claims/{hostname}`: point a name held for the caller at a site
/// they published. The host already serving it is repointed rather than
/// replaced, so the name never stops serving. Neither metered nor counted
/// against the quota: the name was already theirs.
pub(super) async fn claim(State(deps): State<Deps>, Member(user): Member, Extension(body): Extension<RawBody>, Path(input): Path<String>) -> ApiResult {
    #[derive(Deserialize)]
    struct Claim {
        address: String,
    }
    let Claim { address } = body.json("Expected a JSON body with the address of your site.")?;
    // Held to the gateway's rules like any other name, since what a claim
    // makes is a host, and a host is what authorizes a certificate.
    let hostname = parse_hostname(&input, &deps.settings.get().allowed_host_suffixes).map_err(bad)?;
    let address = deps.site_lookup.resolve(&address).await.map_err(bad)?;
    if hostname == deps.dashboard_host {
        return Err(ApiError::Conflict("That domain serves the dashboard itself.".into()));
    }

    enum Outcome {
        Missing,
        Taken,
        Claimed(Host, Option<String>),
    }
    let (u, name, addr) = (user.clone(), hostname.clone(), address.clone());
    let outcome = deps
        .db
        .call(move |conn| {
            // Immediate, since it reads before it writes.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let claim: Option<(String, String, Option<i64>)> = tx
                .query_row("SELECT owner_pubkey, source, claimed_at FROM legacy_claims WHERE hostname = ?", [&name], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let source = match claim {
                Some((owner, _, _)) if owner != u.pubkey => return Ok(Outcome::Missing),
                None => return Ok(Outcome::Missing),
                Some((_, _, Some(_))) => return Ok(Outcome::Taken),
                Some((_, source, None)) => source,
            };

            let now = crate::util::now();
            let previous = load_host(&tx, &name)?;
            let id = match &previous {
                Some(host) => {
                    // The pin, if there was one, belonged to the archive's copy.
                    tx.execute(
                        "UPDATE hosts SET pubkey = ?, kind = ?, identifier = ?, pinned_event_id = NULL, updated_at = ? WHERE id = ?",
                        params![addr.pubkey, addr.kind, addr.identifier, now, host.id],
                    )?;
                    host.id
                }
                None => {
                    // The sites a migration carries came from a service that
                    // fell back to the site's shell for unknown paths, and were
                    // built expecting it.
                    tx.execute(
                        "INSERT INTO hosts (hostname, pubkey, kind, identifier, pinned_event_id, enabled, hidden, redirect_www, spa, csp, seo,
                           merge_deployments, analytics, analytics_script, link_previews, errors, created_by, created_at, updated_at)
                         VALUES (?, ?, ?, ?, NULL, 1, 0, 1, 1, 1, 1, 0, 0, 1, 0, 0, ?, ?, ?)",
                        params![name, addr.pubkey, addr.kind, addr.identifier, u.pubkey, now, now],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            tx.execute("INSERT OR IGNORE INTO host_grants (user_pubkey, host_id, created_at) VALUES (?, ?, ?)", params![u.pubkey, id, now])?;
            tx.execute("UPDATE legacy_claims SET claimed_at = ?, claimed_by = ? WHERE hostname = ?", params![now, u.pubkey, name])?;
            let old = previous.as_ref().map(|host| json!({ "address": site_key(&host.address()) }));
            audit(&tx, &u.pubkey, "host.claim", Some(&name), old.as_ref(), Some(&json!({ "source": source, "address": site_key(&addr) })))?;
            tx.commit()?;
            let host = host_by_id(conn, id)?.ok_or_else(|| anyhow::anyhow!("a claimed host vanished"))?;
            Ok(Outcome::Claimed(host, previous.map(|h| h.pubkey)))
        })
        .await?;

    let (host, previous) = match outcome {
        Outcome::Missing => return Err(no_claim()),
        Outcome::Taken => return Err(ApiError::Conflict(format!("{hostname} has already been claimed."))),
        Outcome::Claimed(host, previous) => (host, previous),
    };
    deps.log.info("host_claimed", fields! { "hostname" => hostname.as_str(), "pubkey" => address.pubkey.as_str(), "actor" => user.pubkey.as_str() });

    deps.serve_cache.clear();
    deps.deployments.hosts_changed();
    deps.deployments.sync_site(host.address());
    deps.deployments.rebuild(vec![host.id]);
    if previous.is_none() {
        deps.tor.hosts_changed();
        if let Some(tls) = &deps.tls {
            tls.hosts_changed();
        }
    }
    ok(json!({ "host": serialize_host(&deps, host).await? }))
}

/// `DELETE /api/claims/{hostname}`: give a name up instead of taking it
/// back. The gateway stops serving it and stops holding it; nothing on the
/// network is touched, since npanel can only speak for what it holds. Works
/// on a claimed name as well as a waiting one, so one button in one list
/// always means the same request.
///
/// The hostname is only normalized, not validated: deleting issues nothing,
/// and the names most worth deleting — ones an import let through that the
/// parser would now refuse — would otherwise be the ones nobody could.
pub(super) async fn delete_claim(State(deps): State<Deps>, Member(user): Member, Path(input): Path<String>) -> ApiResult {
    let hostname = normalize_hostname(&input);
    let (u, name) = (user.clone(), hostname.clone());
    let deleted = deps
        .db
        .call(move |conn| {
            // Immediate, since it reads before it writes.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let claim: Option<(String, String, Option<i64>)> = tx
                .query_row("SELECT owner_pubkey, source, claimed_at FROM legacy_claims WHERE hostname = ?", [&name], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let Some((_, source, claimed_at)) = claim.filter(|(owner, ..)| *owner == u.pubkey) else {
                return Ok(None);
            };
            let host = load_host(&tx, &name)?;
            if let Some(host) = &host {
                tx.execute("DELETE FROM hosts WHERE id = ?", [host.id])?;
            }
            tx.execute("DELETE FROM legacy_claims WHERE hostname = ?", [&name])?;
            let old = json!({ "source": source, "claimed": claimed_at.is_some(), "address": host.as_ref().map(|h| site_key(&h.address())) });
            audit(&tx, &u.pubkey, "claim.delete", Some(&name), Some(&old), None)?;
            tx.commit()?;
            Ok(Some(host.is_some()))
        })
        .await?;
    let Some(served) = deleted else {
        return Err(no_claim());
    };

    deps.log.info("claim_deleted", fields! { "hostname" => hostname.as_str(), "actor" => user.pubkey.as_str(), "served" => served });
    if served {
        deps.serve_cache.clear();
        deps.deployments.hosts_changed();
        deps.tor.hosts_changed();
        if let Some(tls) = &deps.tls {
            tls.hosts_changed();
        }
        deps.analytics.hosts_changed().await;
        deps.errors.hosts_changed().await;
    }
    ok(json!({ "ok": true }))
}
