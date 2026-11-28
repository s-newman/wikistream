use std::io::Write;

use anyhow::{Context, anyhow};
use chrono::{DateTime, NaiveDateTime, Timelike, Utc};
use serde_json::{Value, from_str};

#[derive(PartialEq, Eq, Hash)]
pub struct PartialEvent {
    val: String,
    /// Field `/meta/dt`
    dt: DateTime<Utc>,
}

impl PartialEvent {
    /// Get a naive version of the event's timestamp at hour precision.
    ///
    /// Used to sort events into hourly groups.
    pub fn hour(&self) -> Option<NaiveDateTime> {
        self.dt
            .naive_utc()
            .with_minute(0)?
            .with_second(0)?
            .with_nanosecond(0)
    }

    fn ord_pair(&self) -> (&DateTime<Utc>, &str) {
        (&self.dt, &self.val)
    }

    pub fn write_line<W: Write>(self, writer: &mut W) -> std::io::Result<()> {
        writer.write_all(self.val.as_bytes())?;
        writer.write_all(b"\n")?;
        Ok(())
    }
}

impl TryFrom<&str> for PartialEvent {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        let serde_val = from_str::<Value>(value)?;
        let dt_str = match serde_val.pointer("/meta/dt") {
            Some(Value::String(str)) => Ok(str),
            Some(_) => Err(anyhow!("value at key /meta/dt was not a string")),
            None => Err(anyhow!("missing required key /meta/dt")),
        }?;

        let dt = DateTime::parse_from_rfc3339(dt_str)
            .context("failed to parse key /meta/dt as timestamp")?;
        let dt = dt.to_utc();

        let val =
            serde_json::to_string(&serde_val).context("failed to serialize event back to JSON")?;

        Ok(Self { val, dt })
    }
}

impl PartialOrd for PartialEvent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PartialEvent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ord_pair().cmp(&other.ord_pair())
    }
}
