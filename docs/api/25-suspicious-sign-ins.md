# Suspicious sign-ins

Every sign-in attempt of a customer or staff member is recorded with its address,
place, device and browser, then scored against the account's own history. A sign-in
that looks unlike the account's earlier ones is e-mailed to its owner with a "This
wasn't me" link; a very unusual one needs an extra step, and is refused for staff.

Refreshing a token and "remember me" renewals are not sign-ins and are not scored.

Configuration: `[security.suspicious_login]` (see
`docs/development/configuration-reference.md`).

## Modes

| `mode` | What happens |
|---|---|
| `act` (default) | Attempts are recorded and scored, and the policies below apply |
| `monitor` | Attempts are recorded and scored, nothing else: use it to tune the scores |
| `off` | Nothing is recorded (the device token is still given) |

## The checks

Each check that fires adds its score. A check scored `0` is off. An account's first
sign-in is new to nothing: there is nothing to compare it with. An account older than
a day with no sign-in on record (unused for more than the 90 days kept, or from
before the log) is not on its first sign-in: its device and address count as new.

The checks compare with the account's successful sign-ins of the last 90 days and
its failed attempts of the last 15 minutes, read apart: many failed attempts never
hide the sign-ins, and many from elsewhere never hide those from the sign-in's own
network or device.

| Check | Score | Fires when |
|---|---:|---|
| `new_device` | 25 | the device never signed in to this account |
| `new_ip` | 10 | the address never signed in to this account |
| `new_country` | 30 | the country never signed in to this account (once a sign-in with a known place is on record) |
| `impossible_travel` | 50 | the trip from the last successful sign-in's place would be faster than `max_speed_kmh` (1000), for places 100 km or more apart |
| `country_not_allowed` | 40 | the country is not in `allowed_countries` (ISO codes, e.g. `["BE", "NL", "FR"]`; empty by default, which allows any) |
| `countries_in_an_hour` | 40 | this sign-in makes `countries_per_hour` (3) countries or more within an hour (2 is ordinary near a border) |
| `failures_before` | 20 | `failures_count` (3) failed attempts or more in the 15 minutes before, from the same /24 (IPv4) or /48 (IPv6) network or the same device |
| `failures_elsewhere` | 20 | `failures_count` (3) failed attempts or more in the 15 minutes before from anywhere, when the sign-in comes from a device and a network the account never signed in with: guessing spread over many networks counts against whoever then signs in from yet another one. Someone else can type these, so this check raises a sign-in to medium at most |
| `recovery_code` | 20 | a recovery code was the second step |

The total gives the level: `medium` from 40, `high` from 70 (`medium`, `high`). High
needs 70 without `failures_elsewhere`: wrong passwords typed elsewhere by someone
else can get the owner e-mailed, never their sign-in refused.

An address without a known place (no GeoIP database, a private address) leaves the
place checks silent; the device and address checks still count.

## Policies (`act` mode)

| Level | Customer | Staff |
|---|---|---|
| `low` | signed in | signed in |
| `medium` | signed in, owner e-mailed | signed in, owner e-mailed |
| `high` | the second factor; without one, a code e-mailed to the account | refused, admins and the owner alerted |

**The owner's e-mail** (medium or high, once signed in) names the time, place,
address and browser, in the account's language: one per account and address every 10
minutes. The browser is named from the `User-Agent` header (`Firefox · Windows`),
never quoted: anyone can write anything in it. Its "This wasn't me" link opens
`{storefront_url}/account/not-me#token=…`: the token comes after `#`, which browsers
never send to a server, so it stays out of access logs and `Referer` headers. That
page reads it, asks the owner to confirm, then calls `POST /auth/sign-in/disown`.

**High, customers.** An account with a second factor gets the usual second step
(`second_factor_required`, see `14-two-factor.md`). An account without one gets a
6-digit code by e-mail:

```json
403 {"error": {"code": "email_code_required", "message": "...", "challenge": "<uuid>"}}
```

`POST /auth/login/email-code` with `{"challenge": "<uuid>", "code": "123456"}` answers
the tokens. The code lasts 10 minutes and takes 5 tries; a new sign-in replaces it
with a new code. Wrong codes count against the login throttle and, like authenticator
codes, against the account whatever the address (after 10 in a row codes wait 15
minutes, doubling each time; `429`), and are recorded as wrong second steps.

At most 10 codes an hour are e-mailed to an account, whatever the addresses asking
(event `sign_in_code_sent` in the security log; a code that could not be prepared
does not count); past that, a sign-in needing one waits:

```json
429 {"error": {"code": "sign_in_code_limit", "message": "..."}}   Retry-After: <seconds>
```

A store without e-mail (`notification_service` not configured) cannot send the code:
the sign-in then goes on, recorded as high risk.

**High, staff.** Refused, whatever the proof (a password and second factor, or a
passkey alone). At the password step the answer is the one of a wrong password
(`401 Invalid email or password`), given before anything else that would show the
password was right (an unverified e-mail, a second step): whoever tried learns
nothing. Nor does the time taken: every password sign-in of a known account is
assessed while its password hash is checked, whatever the password, so the
assessment's queries hide under the hash check. A refusal after a second step or a passkey (which already showed it) says
so; a recovery code given as the second step is judged again with its score, from
the address it came from, before it is used (a refused staff member keeps it):

```json
403 {"error": {"code": "sign_in_refused", "message": "This sign-in was blocked to protect the account: ask an administrator"}}
```

The attempt is recorded as `refused` (in the background at the password step), and
`[notifications] admin_email` gets an alert with the account, place, browser and the
checks that fired. The staff member is e-mailed too ("A sign-in to your account was
blocked", in their language): if it wasn't them, someone knows the password, which
they change. One alert and one e-mail per account every 10 minutes; every refusal is
recorded.

The sign-in that ends a staff member's enrolment (the first second factor added with
the setup token) is recorded like any other and gives a device token.

**Failed attempts** (a wrong password, a wrong second step) are recorded in the
background, so a known account answers as fast as an unknown e-mail. They count in
`failures_before` for the next sign-in from their network or device, and in
`failures_elsewhere` for a sign-in from a device and a network new to the account. An IPv4 address
seen as IPv6 (`::ffff:a.b.c.d`, on a dual-stack listener) counts as the IPv4 address
it is.

**Refreshing a session** (`POST /auth/refresh`) is scored too, against the account's
sign-ins; send `X-Device-Token` with it. A high-risk refresh (a stolen refresh token
used from far away) ends the session (`revoked_reason` `risky_refresh`, its access
tokens with it) and answers `401`; it is recorded as `refused` with method `refresh`,
the owner is e-mailed ("A session of your account was ended": when, where, which
browser, and to sign out everywhere and change the password if it wasn't them) and,
for a staff member, the store's admin address is alerted ("Staff session ended", with
the checks that fired); each at most once in a while per account. Other refreshes are not recorded: they are no sign-ins, and their addresses don't
become the account's known ones. In `monitor` mode refreshes are scored in the
background and a high-risk one is only logged. A refresh sent with a valid device
token answers it renewed for another 180 days (`device_token`): keep it in place of
the old one, so a device stays known while its sessions go on.

## The device token

A device is known by a token the API gives at each sign-in, in the answer's
`device_token` field (`POST /auth/login`, the second steps, the passkey sign-in and
the e-mailed code). The app keeps it and sends it back on the account's later
sign-ins and refreshes in the `X-Device-Token` header. The token is the device's
random id, the account and the day it was given, signed with a key derived from the
JWT secret. It names the device for that account only, for 180 days: each sign-in
gives a new one. A missing, altered or older token, or one given to another account,
is a new device, which gets a new id: two accounts signing in on one browser get a
device id each, so nothing ties them together. An app shared by several accounts
keeps one token per account. Changing `security.jwt.secret` makes every device new
once.

The API sets no cookie for it (CORS runs without credentials). Keep the token next to
the refresh token: in the app's private storage on mobile, in local storage on the web.
Browsers send the header only if CORS allows it: it is in the default
`[server.cors] allowed_headers`; a store that lists its own headers adds
`X-Device-Token`.

## Routes

### `POST /auth/sign-in/disown` (public)

```json
{ "token": "<from the link>" }
```

The owner says a sign-in was not theirs. In one transaction every session of the
account ends, its password is removed (it must be reset through "forgot password"
before the next password sign-in), pending sign-in steps are dropped, and the second
factors (passkeys, authenticator app, recovery codes) added since that sign-in are
removed: whoever signed in may have added one. Those the account had before stay, so
someone who only reads the mailbox cannot use the link and a reset to sign in
without them. The disowned sign-in, and every sign-in from its device, stop counting
among the account's known ones: if whoever it was gets the new password, their next
sign-in is new again. The event
`sign_in_disowned` is written to the security log with the address the link was used
from.

Answers `{"password_reset_required": true}`, or `404` when the link was already used
or its sign-in is more than 7 days old.

### `GET /customers/me/security/sign-ins` (JWT)

The account's latest 30 attempts, newest first. Send `X-Device-Token` to have
`this_device` marked. Addresses show as their network (`ip_shortened` is always
true here): whoever holds a session learns no more of the owner's whereabouts.

```json
{ "sign_ins": [{
  "id": "…", "at": "2026-12-02T09:14:03Z",
  "result": "succeeded",
  "ip": "203.0.113.0", "ip_shortened": true,
  "country": "BE", "city": "Brussels",
  "user_agent": "Mozilla/5.0 …",
  "method": "pwd+otp",
  "risk": 35, "level": "low",
  "flags": [{"check": "new_device", "score": 25}, {"check": "new_ip", "score": 10}],
  "this_device": true
}]}
```

`result`: `succeeded`, `wrong_password`, `wrong_second_step` or `refused`. `method`
(successful sign-ins): the proofs given: `pwd`, `pwd+otp`, `pwd+recovery`,
`pwd+hwk` (password, then a passkey), `hwk+user` (a passkey alone) or `pwd+email`
(password, then the e-mailed code).

### `POST /customers/me/security/sign-out-others` (JWT)

Ends every session of the account except the one asking: `{"ended": 3}`. Needs a
recent proof of identity, as adding a second factor does (a sign-in or
`/auth/reauth*` in the last 5 minutes; a refreshed access token is none): `403
reauth_required` otherwise. Whoever took over a session can't lock the owner's
devices out with it.

### Admin routes (admins only)

| Route | Answer |
|---|---|
| `GET /admin/staff/:id/sign-ins` | `{"email": "...", "sign_ins": [...]}`: the account's address and latest 100 attempts, as above but with full addresses for 30 days; `404` for an unknown account |
| `GET /admin/security/sign-ins?limit=&before=` | `{"sign_ins": [...]}`: the store's high-risk attempts, newest first, each with `customer_id`, `email` and `staff`. `limit` 1–200 (default 50); `before` = the `at` of the last one seen, for the next page |

Each look is written to the security log: `sign_ins_viewed` on the account looked at
(`actor_id` = the admin), `risky_sign_ins_viewed` on the admin's own account (with
`limit` and `before`).

## Places: the GeoIP database

Places come from a local database file in the MaxMind format: DB-IP Lite City
(free, CC BY 4.0) or MaxMind GeoLite2 City. No address is sent to an outside service.

- `geoip_path` unset: no places, so the place checks stay silent, and few sign-ins
  can reach `high` (the API warns at start in `act` mode).
- `geoip_auto_update = true` (default): once a day the API checks the file, and
  downloads this month's DB-IP Lite City to `geoip_path` when the file is missing or
  older than 32 days (a file dated up to two days ahead, by a clock set
  differently, counts as recent; further ahead, as old). One process at a time
  downloads a file: it holds a system lock on a `<file name>.lock` file beside it
  (readable and writable by its user only, never reached through a link), which
  ends with the process however it stops, so no file date is trusted. While
  another process holds it the check comes back after 15 minutes; after an hour of
  that the lock is taken for something else's and the download goes ahead, as it
  does when the lock can't be taken at all (no rights, no locks on the file
  system): two downloads at once are harmless, a database never refreshed is not.
  After a failed download the check comes back after an hour. Servers with a copy
  of their own each keep theirs current. The download is over HTTPS only
  and goes to disk as it comes (at most 256 MB), is unpacked from disk beside the
  file (at most 512 MB), checked, and renamed over it; the files left on the way are
  removed whatever happens. Stores of one process naming the same file share one copy
  in memory.
- Set it to `false` to manage the file yourself (GeoLite2 needs a MaxMind account).
  The file is read again when it changes.

With DB-IP Lite, credit "IP geolocation by DB-IP" with a link to <https://db-ip.com>,
for example in the privacy notice.

## Keeping data

A daily job (one store instance at a time) shortens the addresses of attempts older
than 30 days to their network (/24 for IPv4, /48 for IPv6; `ip_shortened`) and deletes
attempts older than 90 days. Deleting an account deletes its attempts.

Mention the recording in the privacy notice: what is kept (time, address, approximate
place, device id, browser, result, score), why (to protect accounts from takeover), and
for how long.

## Storage

Table `sign_in_attempts` (migration 058). The "This wasn't me" token is kept only as
a SHA-256 hash; the e-mailed code as a salted SHA-256 hash in the sign-in challenge.
