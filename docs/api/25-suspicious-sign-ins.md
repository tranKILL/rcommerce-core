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
hide the sign-ins.

| Check | Score | Fires when |
|---|---:|---|
| `new_device` | 25 | the device never signed in to this account |
| `new_ip` | 10 | the address never signed in to this account |
| `new_country` | 30 | the country never signed in to this account (once a sign-in with a known place is on record) |
| `impossible_travel` | 50 | the trip from the last successful sign-in's place would be faster than `max_speed_kmh` (1000), for places 100 km or more apart |
| `country_not_allowed` | 40 | the country is not in `allowed_countries` (ISO codes, e.g. `["BE", "NL", "FR"]`; empty by default, which allows any) |
| `countries_in_an_hour` | 40 | this sign-in makes `countries_per_hour` (3) countries or more within an hour (2 is ordinary near a border) |
| `failures_before` | 20 | `failures_count` (3) failed attempts or more in the 15 minutes before |
| `recovery_code` | 20 | a recovery code was the second step |

The total gives the level: `medium` from 40, `high` from 70 (`medium`, `high`).

An address without a known place (no GeoIP database, a private address) leaves the
place checks silent; the device and address checks still count.

## Policies (`act` mode)

| Level | Customer | Staff |
|---|---|---|
| `low` | signed in | signed in |
| `medium` | signed in, owner e-mailed | signed in, owner e-mailed |
| `high` | the second factor; without one, a code e-mailed to the account | refused, admins alerted |

**The owner's e-mail** (medium or high, once signed in) names the time, place,
address and browser, in the account's language: one per account and address every 10
minutes. The browser is named from the `User-Agent` header (`Firefox · Windows`),
never quoted: anyone can write anything in it. Its "This wasn't me" link opens
`{storefront_url}/account/not-me?token=…`; that page asks the owner to confirm, then
calls `POST /auth/sign-in/disown`.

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

A store without e-mail (`notification_service` not configured) cannot send the code:
the sign-in then goes on, recorded as high risk.

**High, staff.** Refused, whatever the proof (a password and second factor, or a
passkey alone). A recovery code given as the second step is judged again with its
score, from the address it came from, before it is used (a refused staff member
keeps it):

```json
403 {"error": {"code": "sign_in_refused", "message": "This sign-in was blocked to protect the account: ask an administrator"}}
```

The attempt is recorded as `refused`, and `[notifications] admin_email` gets an alert
with the account, place, browser and the checks that fired (one per account every 10
minutes; every refusal is recorded).

The sign-in that ends a staff member's enrolment (the first second factor added with
the setup token) is recorded like any other and gives a device token.

**Failed attempts** (a wrong password, a wrong second step) are recorded in the
background, so a known account answers as fast as an unknown e-mail. They count in
`failures_before` for the next sign-in.

## The device token

A device is known by a token the API gives at each sign-in, in the answer's
`device_token` field (`POST /auth/login`, the second steps, the passkey sign-in and
the e-mailed code). The app keeps it and sends it back on later sign-ins in the
`X-Device-Token` header; a missing, unknown or altered token is a new device, which
gets a new token. The token is the device's random id signed with the JWT secret:
changing `security.jwt.secret` makes every device new once.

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
without them. The event
`sign_in_disowned` is written to the security log with the address the link was used
from.

Answers `{"password_reset_required": true}`, or `404` when the link was already used
or is more than 14 days old.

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

Ends every session of the account except the one asking: `{"ended": 3}`.

### Admin routes (admins only)

| Route | Answer |
|---|---|
| `GET /admin/staff/:id/sign-ins` | `{"email": "...", "sign_ins": [...]}`: the account's address and latest 100 attempts, as above but with full addresses for 30 days; `404` for an unknown account |
| `GET /admin/security/sign-ins?limit=&before=` | `{"sign_ins": [...]}`: the store's high-risk attempts, newest first, each with `customer_id`, `email` and `staff`. `limit` 1–200 (default 50); `before` = the `at` of the last one seen, for the next page |

## Places: the GeoIP database

Places come from a local database file in the MaxMind format: DB-IP Lite City
(free, CC BY 4.0) or MaxMind GeoLite2 City. No address is sent to an outside service.

- `geoip_path` unset: no places, so the place checks stay silent, and few sign-ins
  can reach `high` (the API warns at start in `act` mode).
- `geoip_auto_update = true` (default): once a day the API checks the file, and
  downloads this month's DB-IP Lite City to `geoip_path` when the file is missing or
  older than 32 days (one store instance at a time). The download is over HTTPS only,
  limited in size, checked, written beside the file under a new name and renamed
  over it. Stores of one process naming the same file share one copy in memory.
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
