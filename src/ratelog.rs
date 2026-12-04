//! Log lines that anyone on the network can make: one per address every
//! [`EVERY`] at info, the rest at debug, so a flood of connections from
//! strangers does not fill the log file (0.72.0).

use std::{
    collections::HashMap,
    fmt,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

/// how often an address may be logged
const EVERY: Duration = Duration::from_secs(10);
/// addresses remembered, at most
const MAX_ADDRESSES: usize = 512;

#[derive(Default)]
pub(crate) struct PerAddress {
    last: HashMap<IpAddr, Instant>,
}

impl PerAddress {
    /// whether `ip` may be logged at `now`; counts it as logged if so
    pub(crate) fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = ip.to_canonical();
        if self.last.len() >= MAX_ADDRESSES && !self.last.contains_key(&ip) {
            self.last.retain(|_, at| now.duration_since(*at) < EVERY);
            if self.last.len() >= MAX_ADDRESSES {
                return false;
            }
        }
        match self.last.get(&ip) {
            Some(at) if now.duration_since(*at) < EVERY => false,
            _ => {
                self.last.insert(ip, now);
                true
            }
        }
    }
}

static LOGGED: Mutex<Option<PerAddress>> = Mutex::new(None);

/// logs `message` about a stranger at `ip`: at info once per address every
/// ten seconds, else at debug
pub(crate) fn stranger(ip: IpAddr, message: fmt::Arguments) {
    let allowed = LOGGED
        .lock()
        .map(|mut l| {
            l.get_or_insert_with(PerAddress::default)
                .allow(ip, Instant::now())
        })
        .unwrap_or(false);
    if allowed {
        log::info!("{message}");
    } else {
        log::debug!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_logged_once_every_ten_seconds() {
        let start = Instant::now();
        let mut log = PerAddress::default();
        let a: IpAddr = "192.168.1.7".parse().unwrap();
        let b: IpAddr = "192.168.1.8".parse().unwrap();
        assert!(log.allow(a, start));
        assert!(!log.allow(a, start + Duration::from_secs(5)));
        assert!(log.allow(b, start + Duration::from_secs(5)));
        assert!(log.allow(a, start + Duration::from_secs(11)));
    }

    #[test]
    fn the_memory_of_addresses_is_bounded() {
        let start = Instant::now();
        let mut log = PerAddress::default();
        for i in 0..(MAX_ADDRESSES + 100) as u32 {
            log.allow(IpAddr::from(i.to_be_bytes()), start);
        }
        assert!(log.last.len() <= MAX_ADDRESSES);
    }
}
