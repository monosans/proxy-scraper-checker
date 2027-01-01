//! Which proxies a client wants.

use std::{fmt, str::FromStr, time::Duration};

use color_eyre::eyre::{OptionExt as _, eyre};
use compact_str::CompactString;

use crate::proxy::ProxyType;

const ANYTHING: &str = "any";
const USERNAME_HELP: &str = "It can be any, or made of country-us,gb protocol-socks5 \
                             max_latency-2 and session-anyname, joined with '-'";

/// An ISO 3166-1 alpha-2 code in upper case.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(Debug))]
pub struct Country([u8; 2]);

impl FromStr for Country {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let code = <[u8; 2]>::try_from(s.trim().as_bytes())
            .ok()
            .filter(|code| code.iter().all(u8::is_ascii_alphabetic))
            .ok_or_eyre(format!("'{s}' is not a two-letter country code, such as US"))?
            .map(|letter| letter.to_ascii_uppercase());
        // The code is GB, and yet everybody writes UK.
        Ok(Self(if code == *b"UK" { *b"GB" } else { code }))
    }
}

impl fmt::Display for Country {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, second] = self.0.map(char::from);
        write!(f, "{first}{second}")
    }
}

pub fn parse_countries(list: &str) -> crate::Result<Vec<Country>> {
    list.split(',').filter(|code| !code.trim().is_empty()).map(str::parse).collect()
}

pub fn parse_max_latency(seconds: &str) -> crate::Result<Duration> {
    seconds
        .parse()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|latency| !latency.is_zero())
        .ok_or_else(|| eyre!("'{seconds}' is not a number of seconds, such as 1.5"))
}

/// An empty filter lets everything through.
#[derive(Clone, Default)]
pub struct Filter {
    pub protocol: Option<ProxyType>,
    pub countries: Vec<Country>,
    pub max_latency: Option<Duration>,
    /// Only proxies that look up the names of sites themselves.
    pub takes_names: bool,
}

impl Filter {
    pub fn allows(&self, protocol: ProxyType, country: Option<Country>, latency: Duration) -> bool {
        self.protocol.is_none_or(|wanted| wanted == protocol)
            && (self.countries.is_empty()
                || country.is_some_and(|country| self.countries.contains(&country)))
            && self.max_latency.is_none_or(|max| latency <= max)
            && !(self.takes_names && protocol == ProxyType::Socks4)
    }
}

/// What a client of the gateway asks for in its username.
#[derive(Clone, Default)]
pub struct Wish {
    pub filter: Filter,
    /// Clients that name the same session get the same proxy while it works.
    pub session: Option<CompactString>,
}

impl Wish {
    /// `country-us,gb-protocol-socks5-max_latency-2-session-anna`, any part of
    /// it, or nothing. Some programs don't send a password without a username,
    /// so there is a word for nothing too.
    pub fn parse(username: &str, default_countries: &[Country]) -> crate::Result<Self> {
        let mut wish = Self {
            filter: Filter { countries: default_countries.to_vec(), ..Filter::default() },
            session: None,
        };
        if username.is_empty() || username == ANYTHING {
            return Ok(wish);
        }
        let mut parts = username.split('-');
        while let Some(name) = parts.next() {
            let value = parts.next().filter(|value| !value.is_empty()).ok_or_eyre(format!(
                "'{name}' has no value in the proxy username. {USERNAME_HELP}"
            ))?;
            match name {
                "country" => wish.filter.countries = parse_countries(value)?,
                "protocol" => wish.filter.protocol = Some(value.parse()?),
                "max_latency" => wish.filter.max_latency = Some(parse_max_latency(value)?),
                "session" => wish.session = Some(value.into()),
                _ => {
                    return Err(eyre!("unknown '{name}' in the proxy username. {USERNAME_HELP}"));
                }
            }
        }
        Ok(wish)
    }
}

#[cfg(test)]
mod tests {
    use super::{Country, Duration, Filter, ProxyType, Wish, parse_countries, parse_max_latency};

    fn country(code: &str) -> Country {
        code.parse().unwrap()
    }

    #[test]
    fn a_country_is_two_letters_in_any_case() {
        assert_eq!(country("us"), country("US"));
        assert_eq!(country("De").to_string(), "DE");
        assert_eq!(country("uk").to_string(), "GB");
        for wrong in ["", "u", "usa", "u1", "\u{444}"] {
            assert!(wrong.parse::<Country>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn countries_come_in_a_list() {
        assert_eq!(parse_countries("us, UK").unwrap(), [country("US"), country("GB")]);
        assert_eq!(parse_countries("").unwrap(), []);
        drop(parse_countries("us,germany").unwrap_err());
    }

    #[test]
    fn a_latency_is_a_positive_number_of_seconds() {
        assert_eq!(parse_max_latency("1.5").unwrap(), Duration::from_millis(1500));
        for wrong in ["", "0", "-1", "nan", "inf", "fast"] {
            assert!(parse_max_latency(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_proxy_has_to_match_everything_asked_for() {
        let latency = Duration::from_secs(1);
        let us = Some(country("US"));
        assert!(Filter::default().allows(ProxyType::Http, None, latency));

        let filter = Filter {
            protocol: Some(ProxyType::Socks5),
            countries: vec![country("US"), country("GB")],
            max_latency: Some(latency),
            takes_names: false,
        };
        assert!(filter.allows(ProxyType::Socks5, us, latency));
        assert!(filter.allows(ProxyType::Socks5, Some(country("GB")), latency));
        assert!(!filter.allows(ProxyType::Http, us, latency));
        assert!(!filter.allows(ProxyType::Socks5, Some(country("DE")), latency));
        assert!(!filter.allows(ProxyType::Socks5, None, latency));
        assert!(!filter.allows(ProxyType::Socks5, us, Duration::from_secs(2)));
    }

    #[test]
    fn a_username_says_what_the_client_wants() {
        let wish =
            Wish::parse("country-us,uk-protocol-socks5-max_latency-2-session-anna", &[]).unwrap();
        assert_eq!(wish.filter.countries, [country("US"), country("GB")]);
        assert!(wish.filter.protocol == Some(ProxyType::Socks5));
        assert_eq!(wish.filter.max_latency, Some(Duration::from_secs(2)));
        assert_eq!(wish.session.unwrap(), "anna");
    }

    #[test]
    fn the_countries_of_the_config_are_only_a_default() {
        let default = [country("DE")];
        assert_eq!(Wish::parse("", &default).unwrap().filter.countries, default);
        assert_eq!(Wish::parse("any", &default).unwrap().filter.countries, default);
        assert_eq!(Wish::parse("session-a", &default).unwrap().filter.countries, default);
        let wish = Wish::parse("country-fr", &default).unwrap();
        assert_eq!(wish.filter.countries, [country("FR")]);
    }

    #[test]
    fn a_mistake_in_the_username_is_never_ignored() {
        for wrong in [
            "user",
            "contry-us",
            "country",
            "country-germany",
            "protocol-ftp",
            "session-a--country-us",
            "session-a-",
            "-",
        ] {
            assert!(Wish::parse(wrong, &[]).is_err(), "{wrong}");
        }
    }
}
