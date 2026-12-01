use std::{cmp::Ordering, fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};

use crate::ArchiveError;

/// A Slack timestamp kept in its original decimal representation and compared
/// using checked integer microseconds.  Floating-point conversion is never
/// used, so values are not silently rounded.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SlackTs {
    raw: String,
    micros: i64,
}

impl SlackTs {
    pub fn parse(value: &str) -> Result<Self, ArchiveError> {
        let Some((seconds, fraction)) = value.split_once('.') else {
            return Err(ArchiveError::InvalidInput("invalid_slack_timestamp"));
        };

        // Exactly one decimal point, with an integer seconds component and
        // precisely six fractional digits.  Slack IDs are non-negative.
        if seconds.is_empty()
            || !seconds.bytes().all(|byte| byte.is_ascii_digit())
            || (seconds.len() > 1 && seconds.starts_with('0'))
            || fraction.len() != 6
            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            || value.matches('.').count() != 1
        {
            return Err(ArchiveError::InvalidInput("invalid_slack_timestamp"));
        }

        let seconds = seconds
            .parse::<i64>()
            .map_err(|_| ArchiveError::InvalidInput("invalid_slack_timestamp"))?;
        let fraction = fraction
            .parse::<i64>()
            .map_err(|_| ArchiveError::InvalidInput("invalid_slack_timestamp"))?;
        let micros = seconds
            .checked_mul(1_000_000)
            .and_then(|value| value.checked_add(fraction))
            .ok_or(ArchiveError::InvalidInput("slack_timestamp_overflow"))?;

        Ok(Self {
            raw: value.to_owned(),
            micros,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub const fn micros(&self) -> i64 {
        self.micros
    }
}

impl fmt::Display for SlackTs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<str> for SlackTs {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl FromStr for SlackTs {
    type Err = ArchiveError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for SlackTs {
    type Error = ArchiveError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl PartialOrd for SlackTs {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SlackTs {
    fn cmp(&self, other: &Self) -> Ordering {
        self.micros.cmp(&other.micros)
    }
}

impl Serialize for SlackTs {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SlackTs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::SlackTs;

    #[test]
    fn parses_without_float_rounding() {
        let ts = SlackTs::parse("1700000000.123456").expect("valid timestamp");
        assert_eq!(ts.as_str(), "1700000000.123456");
        assert_eq!(ts.micros(), 1_700_000_000_123_456);
        assert!(SlackTs::parse("1700000000.123457").unwrap() > ts);
    }

    #[test]
    fn rejects_aliases_and_non_six_digit_values() {
        for value in [
            "00.000000",
            "01.000000",
            "1.00000",
            "1.0000000",
            "1",
            "1e0.000000",
            "-1.000000",
            "1.000000.0",
        ] {
            assert!(SlackTs::parse(value).is_err(), "accepted {value}");
        }
        assert!(SlackTs::parse("0.000000").is_ok());
    }

    #[test]
    fn serde_is_a_string() {
        let value = SlackTs::parse("2.000001").unwrap();
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "\"2.000001\"");
        let decoded: SlackTs = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, value);
        assert!(serde_json::from_str::<SlackTs>("2.1").is_err());
    }
}
