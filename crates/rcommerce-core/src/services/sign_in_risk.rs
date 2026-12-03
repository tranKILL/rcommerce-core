//! How suspicious a sign-in looks: how unlike the account's earlier sign-ins it is.
//!
//! Each check looks at the account's recent sign-in attempts and this one, and either
//! passes or flags the attempt with a score. The scores add up; the total is compared
//! with the `medium` and `high` thresholds of [`Rules`]. A check is a [`Check`], so
//! stores can add their own.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::IpAddr;
use uuid::Uuid;

/// Where an address is, from the GeoIP database
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// ISO 3166-1 alpha-2 code (`BE`)
    pub country: String,
    pub city: Option<String>,
    pub latitude: f64,
    pub longitude: f64,
}

/// Finds where an address is (a GeoIP database)
pub trait Locate: Send + Sync {
    fn place(&self, ip: IpAddr) -> Option<Place>;
}

/// No GeoIP database: no address has a known place, so the place checks pass
pub struct Nowhere;

impl Locate for Nowhere {
    fn place(&self, _ip: IpAddr) -> Option<Place> {
        None
    }
}

/// A sign-in attempt: an earlier one from the account's history, or the one assessed
#[derive(Debug, Clone)]
pub struct Attempt {
    pub at: DateTime<Utc>,
    pub ip: IpAddr,
    /// The device's id, when the client sent a valid device token
    pub device: Option<Uuid>,
    /// None when the address is not in the GeoIP database (or there is none)
    pub place: Option<Place>,
    /// Whether it ended with a sign-in (history only: the assessed attempt is
    /// judged before it does)
    pub succeeded: bool,
    /// Whether a recovery code was its second step
    pub recovery_code: bool,
}

/// `[security.suspicious_login]`: the score of each check and the thresholds
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// From this total the account's owner is e-mailed
    pub medium: u32,
    /// From this total customers need a second step and staff are refused
    pub high: u32,
    /// A device the account never signed in with
    pub new_device: u32,
    /// An address the account never signed in from
    pub new_ip: u32,
    /// A country the account never signed in from
    pub new_country: u32,
    /// Faster than `max_speed_kmh` from the place of the last sign-in
    pub impossible_travel: u32,
    pub max_speed_kmh: f64,
    /// A country outside `allowed_countries` (ISO codes; empty = any country)
    pub country_not_allowed: u32,
    pub allowed_countries: Vec<String>,
    /// Sign-ins from `countries_per_hour` countries or more within an hour
    pub countries_in_an_hour: u32,
    pub countries_per_hour: usize,
    /// `failures_count` failed attempts or more in the 15 minutes before, from the
    /// same /24 or /48 network or the same device
    pub failures_before: u32,
    pub failures_count: usize,
    /// `failures_count` failed attempts or more in the 15 minutes before from
    /// anywhere, when the attempt comes from a device and a network the account
    /// never signed in with. Someone else can type them, so this check raises a
    /// sign-in to medium at most: it never makes one high on its own
    pub failures_elsewhere: u32,
    /// A recovery code as the second step
    pub recovery_code: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            medium: 40,
            high: 70,
            new_device: 25,
            new_ip: 10,
            new_country: 30,
            impossible_travel: 50,
            max_speed_kmh: 1000.0,
            country_not_allowed: 40,
            allowed_countries: Vec::new(),
            countries_in_an_hour: 40,
            countries_per_hour: 3,
            failures_before: 20,
            failures_count: 3,
            failures_elsewhere: 20,
            recovery_code: 20,
        }
    }
}

/// One check that flagged the attempt
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Flag {
    /// The check's name (`new_device`)
    pub check: &'static str,
    pub score: u32,
}

/// How suspicious the attempt is
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Low,
    Medium,
    High,
}

/// The outcome of [`Assessor::assess`]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Assessment {
    pub score: u32,
    pub level: Level,
    /// The checks that fired, in the order they ran
    pub flags: Vec<Flag>,
}

/// One check: `None` passes, `Some(flag)` flags the attempt
pub trait Check: Send + Sync {
    /// `history`: the account's earlier attempts, newest first
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag>;
}

/// The checks of [`Rules`], plus any added with [`Assessor::with`]
pub struct Assessor {
    checks: Vec<Box<dyn Check>>,
    medium: u32,
    high: u32,
}

impl Assessor {
    /// The built-in checks with the scores of `rules`
    pub fn new(rules: &Rules) -> Self {
        let checks: Vec<Box<dyn Check>> = vec![
            Box::new(NewDevice(rules.new_device)),
            Box::new(NewIp(rules.new_ip)),
            Box::new(NewCountry(rules.new_country)),
            Box::new(ImpossibleTravel {
                score: rules.impossible_travel,
                max_kmh: rules.max_speed_kmh,
            }),
            Box::new(CountryNotAllowed {
                score: rules.country_not_allowed,
                allowed: rules.allowed_countries.clone(),
            }),
            Box::new(CountriesInAnHour {
                score: rules.countries_in_an_hour,
                countries: rules.countries_per_hour,
            }),
            Box::new(FailuresBefore {
                score: rules.failures_before,
                count: rules.failures_count,
            }),
            Box::new(FailuresElsewhere {
                score: rules.failures_elsewhere,
                count: rules.failures_count,
            }),
            Box::new(RecoveryCode(rules.recovery_code)),
        ];
        Self {
            checks,
            medium: rules.medium,
            high: rules.high,
        }
    }

    /// Add a check of the store's own
    pub fn with(mut self, check: Box<dyn Check>) -> Self {
        self.checks.push(check);
        self
    }

    /// Score `attempt` against `history` (the account's earlier attempts, newest
    /// first). A check scored 0 is off: it never shows among the flags. High needs
    /// `high` without the checks someone else can fire ([`UP_TO_MEDIUM`]).
    pub fn assess(&self, history: &[Attempt], attempt: &Attempt) -> Assessment {
        let flags: Vec<Flag> = self
            .checks
            .iter()
            .filter_map(|c| c.check(history, attempt))
            .filter(|f| f.score > 0)
            .collect();
        let score = flags.iter().map(|f| f.score).sum();
        let firm: u32 = flags
            .iter()
            .filter(|f| !UP_TO_MEDIUM.contains(&f.check))
            .map(|f| f.score)
            .sum();
        let level = if firm >= self.high {
            Level::High
        } else if score >= self.medium {
            Level::Medium
        } else {
            Level::Low
        };
        Assessment {
            score,
            level,
            flags,
        }
    }
}

/// Checks someone else can fire (wrong passwords typed elsewhere): they raise a
/// sign-in to medium at most, so that they can't get the owner's sign-in refused
const UP_TO_MEDIUM: [&str; 1] = ["failures_elsewhere"];

/// How far back failed attempts count against a sign-in, in minutes
pub const FAILURE_WINDOW_MINUTES: i64 = 15;

/// The account's earlier sign-ins that succeeded
fn sign_ins(history: &[Attempt]) -> impl Iterator<Item = &Attempt> {
    history.iter().filter(|a| a.succeeded)
}

/// A device the account never signed in with (or no valid device token)
struct NewDevice(u32);

impl Check for NewDevice {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let first = sign_ins(history).next().is_none();
        let known = attempt
            .device
            .is_some_and(|d| sign_ins(history).any(|a| a.device == Some(d)));
        (!first && !known).then_some(Flag {
            check: "new_device",
            score: self.0,
        })
    }
}

/// An address the account never signed in from
struct NewIp(u32);

impl Check for NewIp {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let first = sign_ins(history).next().is_none();
        let known = sign_ins(history).any(|a| a.ip == attempt.ip);
        (!first && !known).then_some(Flag {
            check: "new_ip",
            score: self.0,
        })
    }
}

/// A country the account never signed in from; passes when the address has no
/// known place
struct NewCountry(u32);

impl Check for NewCountry {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let country = &attempt.place.as_ref()?.country;
        // nothing to compare with until a sign-in with a known place
        let first = !sign_ins(history).any(|a| a.place.is_some());
        let known =
            sign_ins(history).any(|a| a.place.as_ref().is_some_and(|p| &p.country == country));
        (!first && !known).then_some(Flag {
            check: "new_country",
            score: self.0,
        })
    }
}

/// Great-circle distance in km
fn distance_km(a: &Place, b: &Place) -> f64 {
    const EARTH_RADIUS_KM: f64 = 6371.0;
    let (lat1, lat2) = (a.latitude.to_radians(), b.latitude.to_radians());
    let dlat = lat2 - lat1;
    let dlon = (b.longitude - a.longitude).to_radians();
    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_KM * h.sqrt().asin()
}

/// GeoIP places are city-level guesses: nearer than this, two places may be the same
const NEAR_KM: f64 = 100.0;

/// Faster than `max_kmh` from the place of the account's last sign-in, and further
/// than [`NEAR_KM`]
struct ImpossibleTravel {
    score: u32,
    max_kmh: f64,
}

impl Check for ImpossibleTravel {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let here = attempt.place.as_ref()?;
        let last = sign_ins(history)
            .filter(|a| a.place.is_some())
            .max_by_key(|a| a.at)?;
        let km = distance_km(last.place.as_ref()?, here);
        // at least a second, so a sign-in at the same instant has a finite speed
        let hours = ((attempt.at - last.at).num_seconds().max(1)) as f64 / 3600.0;
        (km >= NEAR_KM && km / hours > self.max_kmh).then_some(Flag {
            check: "impossible_travel",
            score: self.score,
        })
    }
}

/// A country outside the store's list; passes when the list is empty or the address
/// has no known place
struct CountryNotAllowed {
    score: u32,
    allowed: Vec<String>,
}

impl Check for CountryNotAllowed {
    fn check(&self, _history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let country = &attempt.place.as_ref()?.country;
        let allowed =
            self.allowed.is_empty() || self.allowed.iter().any(|c| c.eq_ignore_ascii_case(country));
        (!allowed).then_some(Flag {
            check: "country_not_allowed",
            score: self.score,
        })
    }
}

/// Sign-ins from `countries` countries or more within an hour, this one included
struct CountriesInAnHour {
    score: u32,
    countries: usize,
}

impl Check for CountriesInAnHour {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let since = attempt.at - Duration::hours(1);
        let countries: HashSet<&str> = sign_ins(history)
            .filter(|a| a.at >= since)
            .chain([attempt])
            .filter_map(|a| a.place.as_ref().map(|p| p.country.as_str()))
            .collect();
        (countries.len() >= self.countries).then_some(Flag {
            check: "countries_in_an_hour",
            score: self.score,
        })
    }
}

/// An IPv4 address written as IPv6 (`::ffff:a.b.c.d`) as the IPv4 address it is;
/// any other address unchanged (`IpAddr::to_canonical` needs Rust 1.75)
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// Whether two addresses are in the same /24 (IPv4) or /48 (IPv6): one office, or
/// a phone changing address within its operator's range. An IPv4 address written
/// as IPv6 (`::ffff:a.b.c.d`) counts as the IPv4 address it is.
pub fn same_network(a: IpAddr, b: IpAddr) -> bool {
    match (canonical_ip(a), canonical_ip(b)) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets()[..3] == b.octets()[..3],
        (IpAddr::V6(a), IpAddr::V6(b)) => a.segments()[..3] == b.segments()[..3],
        _ => false,
    }
}

/// Whether `a` came from `attempt`'s /24 or /48 network or from its device
fn near(a: &Attempt, attempt: &Attempt) -> bool {
    same_network(a.ip, attempt.ip) || (a.device.is_some() && a.device == attempt.device)
}

/// Whether `attempt` comes from a device and a network the account never signed in
/// with, although it signed in before (`history`: its earlier attempts). Failures
/// from anywhere count against such a sign-in ([`FailuresElsewhere`]): someone who
/// guessed the password from many networks signs in from yet another one, while
/// the owner's own device or network is never pushed up by someone else's wrong
/// passwords.
pub fn unfamiliar(history: &[Attempt], attempt: &Attempt) -> bool {
    sign_ins(history).next().is_some() && !sign_ins(history).any(|a| near(a, attempt))
}

/// The failed attempts of the 15 minutes before `attempt`
fn failures_before<'a>(
    history: &'a [Attempt],
    attempt: &Attempt,
) -> impl Iterator<Item = &'a Attempt> {
    let since = attempt.at - Duration::minutes(FAILURE_WINDOW_MINUTES);
    history
        .iter()
        .filter(move |a| !a.succeeded && a.at >= since)
}

/// `count` failed attempts or more in the 15 minutes before, from this attempt's
/// network or device: wrong passwords typed elsewhere by someone else can't push
/// the owner's sign-in up
struct FailuresBefore {
    score: u32,
    count: usize,
}

impl Check for FailuresBefore {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        let failures = failures_before(history, attempt)
            .filter(|a| near(a, attempt))
            .count();
        (failures >= self.count).then_some(Flag {
            check: "failures_before",
            score: self.score,
        })
    }
}

/// `count` failed attempts or more in the 15 minutes before from anywhere, against
/// an [`unfamiliar`] attempt whose own network and device saw fewer: guessing
/// spread over many networks. One of [`UP_TO_MEDIUM`]
struct FailuresElsewhere {
    score: u32,
    count: usize,
}

impl Check for FailuresElsewhere {
    fn check(&self, history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        if !unfamiliar(history, attempt) {
            return None;
        }
        let all = failures_before(history, attempt).count();
        let near_by = failures_before(history, attempt)
            .filter(|a| near(a, attempt))
            .count();
        (all >= self.count && near_by < self.count).then_some(Flag {
            check: "failures_elsewhere",
            score: self.score,
        })
    }
}

/// A recovery code as the second step: the authenticator may be lost, or stolen codes
/// used
struct RecoveryCode(u32);

impl Check for RecoveryCode {
    fn check(&self, _history: &[Attempt], attempt: &Attempt) -> Option<Flag> {
        attempt.recovery_code.then_some(Flag {
            check: "recovery_code",
            score: self.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn brussels() -> Place {
        Place {
            country: "BE".into(),
            city: Some("Brussels".into()),
            latitude: 50.85,
            longitude: 4.35,
        }
    }

    fn amsterdam() -> Place {
        Place {
            country: "NL".into(),
            city: Some("Amsterdam".into()),
            latitude: 52.37,
            longitude: 4.90,
        }
    }

    fn new_york() -> Place {
        Place {
            country: "US".into(),
            city: Some("New York".into()),
            latitude: 40.71,
            longitude: -74.01,
        }
    }

    fn paris() -> Place {
        Place {
            country: "FR".into(),
            city: Some("Paris".into()),
            latitude: 48.86,
            longitude: 2.35,
        }
    }

    fn minutes_ago(minutes: i64, place: Place) -> Attempt {
        Attempt {
            at: Utc::now() - Duration::minutes(minutes),
            place: Some(place),
            ..usual(0)
        }
    }

    fn device(n: u128) -> Option<Uuid> {
        Some(Uuid::from_u128(n))
    }

    /// A successful sign-in `hours_ago`, from device 1 at 203.0.113.7 in Brussels
    fn usual(hours_ago: i64) -> Attempt {
        Attempt {
            at: Utc::now() - Duration::hours(hours_ago),
            ip: "203.0.113.7".parse().unwrap(),
            device: device(1),
            place: Some(brussels()),
            succeeded: true,
            recovery_code: false,
        }
    }

    fn assess(history: &[Attempt], attempt: &Attempt) -> Assessment {
        Assessor::new(&Rules::default()).assess(history, attempt)
    }

    fn checks(a: &Assessment) -> Vec<&'static str> {
        a.flags.iter().map(|f| f.check).collect()
    }

    #[test]
    fn a_device_the_account_never_signed_in_with_scores_25() {
        let attempt = Attempt {
            device: device(2),
            ..usual(0)
        };
        let a = assess(&[usual(24)], &attempt);
        assert_eq!(checks(&a), ["new_device"]);
        assert_eq!(a.score, 25);
    }

    #[test]
    fn the_first_sign_in_of_an_account_is_not_new_to_anything() {
        let attempt = Attempt {
            device: None,
            ..usual(0)
        };
        let a = assess(&[], &attempt);
        assert_eq!(a.flags, []);
        assert_eq!(a.level, Level::Low);
    }

    #[test]
    fn an_address_the_account_never_signed_in_from_scores_10() {
        let attempt = Attempt {
            ip: "198.51.100.20".parse().unwrap(),
            ..usual(0)
        };
        let a = assess(&[usual(24)], &attempt);
        assert_eq!(checks(&a), ["new_ip"]);
        assert_eq!(a.score, 10);
    }

    #[test]
    fn a_country_the_account_never_signed_in_from_scores_30() {
        let attempt = Attempt {
            ip: "198.51.100.20".parse().unwrap(),
            place: Some(amsterdam()),
            ..usual(0)
        };
        let a = assess(&[usual(24)], &attempt);
        assert_eq!(checks(&a), ["new_ip", "new_country"]);
        assert_eq!(a.score, 40);
    }

    #[test]
    fn the_total_reaching_40_is_medium_and_reaching_70_high() {
        let from_amsterdam = Attempt {
            ip: "198.51.100.20".parse().unwrap(),
            place: Some(amsterdam()),
            ..usual(0)
        };
        assert_eq!(assess(&[usual(24)], &from_amsterdam).level, Level::Medium);

        let new_phone_too = Attempt {
            device: device(2),
            ..from_amsterdam
        };
        let rules = Rules {
            new_device: 30,
            ..Rules::default()
        };
        let a = Assessor::new(&rules).assess(&[usual(24)], &new_phone_too);
        assert_eq!((a.score, a.level), (70, Level::High));
    }

    #[test]
    fn faster_than_1000_kmh_since_the_last_sign_in_is_impossible_travel() {
        // Brussels to New York is about 5,900 km: 2 hours is about 2,950 km/h
        let attempt = Attempt {
            ip: "192.0.2.50".parse().unwrap(),
            place: Some(new_york()),
            ..usual(0)
        };
        let anywhere = Rules {
            allowed_countries: Vec::new(),
            ..Rules::default()
        };
        let a = Assessor::new(&anywhere).assess(&[usual(2)], &attempt);
        assert_eq!(checks(&a), ["new_ip", "new_country", "impossible_travel"]);
        assert_eq!((a.score, a.level), (90, Level::High));
    }

    #[test]
    fn places_closer_than_100_km_are_never_impossible_travel() {
        // GeoIP places are city-level guesses: Brussels to Antwerp (about 40 km) in a
        // minute is a phone changing networks, not a flight
        let antwerp = Place {
            country: "BE".into(),
            city: Some("Antwerp".into()),
            latitude: 51.22,
            longitude: 4.40,
        };
        let earlier = Attempt {
            at: Utc::now() - Duration::minutes(1),
            ..usual(0)
        };
        let attempt = Attempt {
            place: Some(antwerp),
            ..usual(0)
        };
        assert_eq!(assess(&[earlier], &attempt).flags, []);
    }

    #[test]
    fn a_country_outside_the_allowed_list_scores_40_even_on_the_first_sign_in() {
        let attempt = Attempt {
            place: Some(new_york()),
            ..usual(0)
        };
        let benelux = Rules {
            allowed_countries: ["BE", "NL", "LU"].map(String::from).to_vec(),
            ..Rules::default()
        };
        let a = Assessor::new(&benelux).assess(&[], &attempt);
        assert_eq!(checks(&a), ["country_not_allowed"]);
        assert_eq!((a.score, a.level), (40, Level::Medium));
    }

    #[test]
    fn any_country_is_allowed_unless_the_store_lists_some() {
        let attempt = Attempt {
            place: Some(new_york()),
            ..usual(0)
        };
        assert!(Rules::default().allowed_countries.is_empty());
        assert_eq!(assess(&[], &attempt).flags, []);
    }

    #[test]
    fn an_earlier_sign_in_known_only_by_its_time_makes_device_and_address_new() {
        // an account that signed in before the log kept anything (or longer ago): its
        // earlier sign-in has no address, device or place
        let forgotten = Attempt {
            at: Utc::now() - Duration::days(200),
            ip: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            device: None,
            place: None,
            succeeded: true,
            recovery_code: false,
        };
        let a = assess(&[forgotten], &usual(0));
        assert_eq!(
            checks(&a),
            ["new_device", "new_ip"],
            "no country to compare"
        );
    }

    #[test]
    fn a_third_country_within_an_hour_scores_40_but_two_do_not() {
        // every country is known to the account (Paris 10 days ago)
        let history = [
            minutes_ago(30, amsterdam()),
            minutes_ago(50, brussels()),
            minutes_ago(14_400, paris()),
        ];
        let a = assess(&history, &minutes_ago(0, paris()));
        assert_eq!(checks(&a), ["countries_in_an_hour"]);
        assert_eq!(a.score, 40);

        // near a border, two countries an hour is a phone changing networks
        let a = assess(&history[1..], &minutes_ago(0, paris()));
        assert_eq!(a.flags, []);
    }

    #[test]
    fn three_failed_attempts_in_the_last_15_minutes_score_20() {
        let failed = |minutes| Attempt {
            succeeded: false,
            ..minutes_ago(minutes, brussels())
        };
        let history = [failed(2), failed(4), failed(6), usual(24)];
        let a = assess(&history, &usual(0));
        assert_eq!(checks(&a), ["failures_before"]);
        assert_eq!(a.score, 20);

        let older = [failed(2), failed(4), failed(20), usual(24)];
        assert_eq!(assess(&older, &usual(0)).flags, []);
    }

    #[test]
    fn an_ipv4_address_written_as_ipv6_is_in_its_own_network_only() {
        let plain: IpAddr = "203.0.113.7".parse().unwrap();
        let mapped: IpAddr = "::ffff:203.0.113.9".parse().unwrap();
        let elsewhere: IpAddr = "::ffff:192.0.2.50".parse().unwrap();
        assert!(same_network(plain, mapped));
        assert!(same_network(mapped, plain));
        assert!(!same_network(mapped, elsewhere));
    }

    #[test]
    fn failures_elsewhere_count_against_a_device_and_network_never_used() {
        let failed = |ip: &str| Attempt {
            ip: ip.parse().unwrap(),
            device: None,
            succeeded: false,
            ..minutes_ago(2, brussels())
        };
        let history = [
            failed("192.0.2.50"),
            failed("198.51.100.20"),
            failed("2001:db8::1"),
            usual(24),
        ];
        // whoever guessed from many networks signs in from yet another one
        let stranger = Attempt {
            ip: "100.64.0.9".parse().unwrap(),
            device: device(7),
            place: None,
            ..usual(0)
        };
        assert_eq!(
            checks(&assess(&history, &stranger)),
            ["new_device", "new_ip", "failures_elsewhere"]
        );
        // the owner's device on the move, or a new phone at home: not theirs
        let on_the_move = Attempt {
            ip: "100.64.0.9".parse().unwrap(),
            place: None,
            ..usual(0)
        };
        assert_eq!(checks(&assess(&history, &on_the_move)), ["new_ip"]);
        let new_phone_at_home = Attempt {
            ip: "203.0.113.50".parse().unwrap(),
            device: device(7),
            ..usual(0)
        };
        assert_eq!(
            checks(&assess(&history, &new_phone_at_home)),
            ["new_device", "new_ip"]
        );
        // a first sign-in is new to nothing, failures elsewhere included
        assert_eq!(assess(&history[..3], &stranger).flags, []);
    }

    #[test]
    fn failures_elsewhere_raise_a_sign_in_to_medium_at_most() {
        let failed = |ip: &str| Attempt {
            ip: ip.parse().unwrap(),
            device: None,
            succeeded: false,
            ..minutes_ago(2, brussels())
        };
        let history = [
            failed("192.0.2.50"),
            failed("198.51.100.20"),
            failed("2001:db8::1"),
            usual(24),
        ];
        // the owner abroad on a new laptop while someone guesses elsewhere: 85, but
        // without the guesser's failures 65, so medium (e-mailed), not refused
        let abroad = Attempt {
            ip: "100.64.0.9".parse().unwrap(),
            device: device(7),
            ..minutes_ago(0, new_york())
        };
        let a = assess(&history, &abroad);
        assert_eq!(
            checks(&a),
            ["new_device", "new_ip", "new_country", "failures_elsewhere"]
        );
        assert_eq!((a.score, a.level), (85, Level::Medium));

        // the same failures typed from the attempt's own network: high
        let near = [
            failed("100.64.0.20"),
            failed("100.64.0.21"),
            failed("100.64.0.22"),
            usual(24),
        ];
        let a = assess(&near, &abroad);
        assert_eq!(
            checks(&a),
            ["new_device", "new_ip", "new_country", "failures_before"]
        );
        assert_eq!((a.score, a.level), (85, Level::High));
    }

    #[test]
    fn against_a_familiar_sign_in_only_failures_from_its_network_or_device_count() {
        let failed = |ip: &str, device| Attempt {
            ip: ip.parse().unwrap(),
            device,
            succeeded: false,
            ..minutes_ago(2, brussels())
        };
        // someone else's wrong passwords, elsewhere, can't push the owner's score
        let elsewhere = [
            failed("192.0.2.50", device(9)),
            failed("192.0.2.51", None),
            failed("2001:db8::1", None),
            usual(24),
        ];
        assert_eq!(assess(&elsewhere, &usual(0)).flags, []);

        // the same /24 (an office, a phone changing address) or the same device count
        let near = [
            failed("203.0.113.8", None),
            failed("203.0.113.200", device(9)),
            failed("192.0.2.50", device(1)),
            usual(24),
        ];
        assert_eq!(checks(&assess(&near, &usual(0))), ["failures_before"]);

        let v6 = |ip: &str| Attempt {
            ip: ip.parse().unwrap(),
            ..usual(0)
        };
        let near_v6 = [
            failed("2001:db8:1:2::1", None),
            failed("2001:db8:1:ffff::1", None),
            failed("2001:db8:1::9", None),
            Attempt {
                ip: "2001:db8:1::5".parse().unwrap(),
                ..usual(24)
            },
        ];
        // the same /48
        assert_eq!(
            checks(&assess(&near_v6, &v6("2001:db8:1::5"))),
            ["failures_before"]
        );
        assert_eq!(assess(&near_v6[..3], &v6("2001:db8:2::5")).flags, []);
    }

    #[test]
    fn a_recovery_code_as_second_step_scores_20() {
        let attempt = Attempt {
            recovery_code: true,
            ..usual(0)
        };
        let a = assess(&[usual(24)], &attempt);
        assert_eq!(checks(&a), ["recovery_code"]);
        assert_eq!(a.score, 20);
    }

    struct NightOwl;

    impl Check for NightOwl {
        fn check(&self, _history: &[Attempt], _attempt: &Attempt) -> Option<Flag> {
            Some(Flag {
                check: "night_owl",
                score: 15,
            })
        }
    }

    #[test]
    fn a_check_of_the_store_counts_like_the_others() {
        let attempt = Attempt {
            device: device(2),
            ..usual(0)
        };
        let a = Assessor::new(&Rules::default())
            .with(Box::new(NightOwl))
            .assess(&[usual(24)], &attempt);
        assert_eq!(checks(&a), ["new_device", "night_owl"]);
        assert_eq!((a.score, a.level), (40, Level::Medium));
    }

    #[test]
    fn a_check_scored_0_is_off() {
        let rules = Rules {
            new_device: 0,
            ..Rules::default()
        };
        let attempt = Attempt {
            device: device(2),
            ..usual(0)
        };
        assert_eq!(
            Assessor::new(&rules).assess(&[usual(24)], &attempt).flags,
            []
        );
    }
}
