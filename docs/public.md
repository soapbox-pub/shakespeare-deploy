# A gateway open to the public

What shakespeare-deploy adds to npanel: strangers can enroll by signing a
request and add sites under domains the operator shares, and names carried over
from the service the gateway replaced can be taken back by the people who held
them. It runs shakespeare.wtf and shakespeare.to, where the Shakespeare app
deploys people's sites.

Everything here is off until an admin turns on `public_registration`. With it
off, the gateway behaves exactly like npanel: a valid signature from a pubkey
with no account gets `403`.

The code is in `src/public.rs` (the rules) and `src/api/public.rs` (the routes
and enrollment). It hooks into `src/api.rs` at a handful of points, which is
what keeps rebasing onto npanel cheap; see [AGENTS.md](../AGENTS.md).

## Public accounts

With `public_registration` on, the first valid NIP-98 request from an unknown
pubkey creates a **public** account and is then served as normal. Nothing else
is sent to register, so an app deploying on someone's behalf never has to
explain that npanel exists.

A public account can hold sites and nothing else. It may:

- add hosts, and rename, repoint, toggle and delete the ones it holds;
- look at their versions, deploy logs and files, and ask for a sync;
- take back or give up names held for it (see [Claims](#claims)).

Everything else is refused with `403`: NIP-05 names, `window.ENV` variables,
grants, users, settings, the activity log, tunnels, storage and status, and
anything to do with analytics, error tracking or link previews, including the
switches that turn them on. NIP-05 names and variables speak for the domain
rather than one site on it. The rest make the gateway do more than serve a
site: store visits and error reports, or run a site's own script for crawlers.

This is an allow-list, enforced twice. `authenticate` refuses a public account
any route not in `ROUTES` (`src/api/public.rs`) before a handler runs, which
covers handlers that never ask who's calling. Handlers take `AuthUser`, which
refuses public accounts, except the ones on the list, which take `Member`. If
the two ever disagree, the route is closed, never open, and a route npanel adds
later is closed to strangers until someone decides otherwise.

A public account's names are narrower than staff's (`parse_public_hostname`,
`src/public.rs`):

- **Exactly one label under an allowed suffix.** A wildcard certificate covers
  one level, so `a.b.example.com` would be a certificate error rather than a
  site.
- **Never the suffix itself**, which would let the first caller take the name
  everyone else's sits under.
- **Not one of `reserved_labels`**: `www`, `mail`, `api` and the like.

Staff and admins are held to none of this.

None of the limits below are proof of identity. A keypair costs nothing, so
someone determined can make as many accounts as they like. What the limits
bound is the careless and the accidental, and every account and site leaves an
audit entry for a takedown to work from.

## Settings

All on the dashboard's **Settings → Public Registration** page.

### `public_registration`

Default `false`. Whether a stranger who signs a request is enrolled on the spot.

It can't be turned on while `allowed_host_suffixes` is empty. Empty means "any
hostname", which for a stranger means any domain on the internet.

### `public_host_quota`

Default `25`, allowed range 1–10000. How many hosts one public account may hold
at once. Deleting one frees its place. Claimed names don't count; they were
already that person's.

### `public_host_limit_per_pubkey`

Default `10`, allowed range 1–10000. Hosts one public account may create per
hour.

### `public_host_limit_total`

Default `200`, allowed range 1–100000. Hosts all public accounts together may
create per hour. An account already over its own limit doesn't spend from this
one too, or it could use up everyone else's.

### `registration_limit_total`

Default `100`, allowed range 1–100000. Public accounts created per hour.
Deliberately global, with no per-pubkey companion: the pubkey is new by
definition, and another costs a keypair. Past it, an unknown pubkey gets the
ordinary `403` until the hour rolls over.

### `reserved_labels`

Names a public account may not take, because they belong to running the domain
rather than to a site on it. Defaults to the usual service names (`www`, `api`,
`mail`, `ns1`–`ns4`, `_dmarc` and the rest) plus npanel's own. One label each,
no dots.

## API

### `GET /api/hosts/:hostname/available`

Unauthenticated: someone choosing a name hasn't decided to make an account yet.

```json
{ "hostname": "mysite.example.org", "available": true }
{ "hostname": "mysite.example.org", "available": false, "reason": "taken" }
{ "hostname": "www.example.org", "available": false, "reason": "invalid", "error": "www is reserved. Choose another name." }
```

Whether a public account could take the name. `reason` is `taken` for a live
site, an archived one and a held claim alike: which it is belongs to whoever
holds it to say. An `invalid` answer carries a sentence written for whoever
typed the name.

A request that carries a NIP-98 header for this URL gets a better answer about
the signer's own names: `"available": true, "reason": "mine"` for a host they
already hold, and `"available": false, "reason": "waiting"` for a name held for
them (see below). A bad signature is the same as none, since the question is
anyone's to ask.

### `POST /api/hosts`, for a public account

As for staff, plus: `400` for a name that isn't one label under an allowed
domain or is reserved; `403` for `analytics`, `link_previews` or `errors` set to
`true`; `403` once the account holds `public_host_quota` sites; and `429` past
either hourly limit. A name held for someone is `409` for everyone, staff
included. Its owner is told to take it back instead.

`PATCH /api/hosts/:hostname` holds a public account to the same naming and
switch rules.

## Claims

When this gateway took over shakespeare.wtf and shakespeare.to from Picohost, the
sites already there were republished under an archive key so they kept working.
That key isn't theirs. Each name's previous owner is recorded in
`legacy_claims`, and these routes are how they stop the archive speaking for
them: they publish their own copy and repoint the name, or give the name up.

The record stays in npanel's database rather than becoming a tag on the
manifests it serves. Published, it would be a permanent, indexed map of which
pubkey deployed which sites. Here it's only ever shown to the person it names.

### `GET /api/claims`

```json
{
  "claims": [
    {
      "hostname": "mysite.example.org",
      "source": "picohost",
      "live": true,
      "address": "35128:<archive pubkey>:mysite",
      "mine": false,
      "manifest": { "kind": 35128, "content": "", "tags": [["d", "mysite"], ["path", "/index.html", "<sha256>"]] },
      "claimed": false,
      "suggestedTitle": "My Site",
      "suggestedDescription": null
    }
  ]
}
```

The caller's names still waiting, ordered by hostname; with `?taken=1`, the
ones they've taken back too. `live` is whether anything is served at the name.
`manifest` is the archive's copy, which is enough to publish the same site
under the owner's own key, file for file. It's `null` when the name already
points at the owner's key (`mine`) or nothing is served. The suggested title and
description come from the site's own pages.

With `?summary=1`, only `{ "waiting": 2, "taken": 1 }`, for an app that wants
to say "names are waiting for you" without paying for the list.

Only ever the caller's own. Nothing answers who holds what.

### `POST /api/claims/:hostname`

```json
{ "address": "npub1..." }
```

Point a name held for the caller at a site they published. The host already
serving it is repointed, not replaced, so the name never stops serving, and
any pin from the archive's copy is cleared. A claim with no host behind it
creates one with `spa` on, since the sites carried over expected it. Either
way the caller is granted the host. Neither metered nor counted against the
quota.

`200` with `{ "host": {...} }`. `404` when there's no claim at that name **or**
it's somebody else's, answered identically. `409` when it's already been
claimed.

### `DELETE /api/claims/:hostname`

Give a name up rather than take it back: the gateway stops serving it and
stops holding it, and anyone may take it after. Nothing on the network is
touched. Works on a claimed name as well as a waiting one. The hostname is
only normalized, not validated, so a name an import let through that the
parser would now refuse can still be got rid of. `404` as for `POST`.

## Deploying

Build with `contrib/release/build.sh`, as for npanel, and run the binary in its
place: the database and blob store are npanel's, and its migrations run
forward from npanel's or from the TypeScript fork's that came before this one.
