use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::time::Duration;
use tokio::process::Command;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceHop {
    pub ttl: u8,
    pub ip: Option<IpAddr>,
    pub rtt: Option<f64>,
}

pub async fn run(dest: IpAddr, iface: Option<&str>) -> Result<Vec<TraceHop>, String> {
    let dest = dest.to_string();
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("tracert");
        c.args(["-d", "-h", "20", "-w", "1000", &dest]);
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("/usr/sbin/traceroute");
        c.args(["-n", "-q", "1", "-w", "1", "-m", "20"]);
        if let Some(i) = iface {
            c.args(["-i", i]);
        }
        c.arg(&dest);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("traceroute");
        c.args(["-n", "-q", "1", "-w", "1", "-m", "20"]);
        if let Some(i) = iface {
            c.args(["-i", i]);
        }
        c.arg(&dest);
        c
    };
    #[cfg(target_os = "windows")]
    let _ = iface;
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| "traceroute timed out".to_string())?
        .map_err(|e| format!("traceroute failed to start: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let hops = if cfg!(target_os = "windows") { parse_windows(&text) } else { parse_unix(&text) };
    if hops.is_empty() {
        return Err(format!("traceroute produced no hops: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(hops)
}

pub fn parse_unix(text: &str) -> Vec<TraceHop> {
    let mut hops = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let Some(ttl) = toks.first().and_then(|t| t.parse::<u8>().ok()) else { continue };
        let ip = toks.iter().skip(1).find_map(|t| t.parse::<IpAddr>().ok());
        let rtt = toks.windows(2).find(|w| w[1] == "ms").and_then(|w| w[0].parse::<f64>().ok());
        hops.push(TraceHop { ttl, ip, rtt });
    }
    hops
}

pub fn parse_windows(text: &str) -> Vec<TraceHop> {
    let mut hops = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let Some(ttl) = toks.first().and_then(|t| t.parse::<u8>().ok()) else { continue };
        let ip = toks.last().and_then(|t| t.trim_matches(['[', ']']).parse::<IpAddr>().ok());
        let rtt = toks
            .windows(2)
            .filter(|w| w[1] == "ms")
            .filter_map(|w| if w[0] == "<1" { Some(0.5) } else { w[0].parse::<f64>().ok() })
            .reduce(f64::min);
        hops.push(TraceHop { ttl, ip, rtt });
    }
    hops
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACOS: &str = "traceroute to 1.1.1.1 (1.1.1.1), 20 hops max, 52 byte packets
 1  192.168.50.1  2.345 ms
 2  185.59.156.1  3.120 ms
 3  *
 4  217.30.200.201  4.501 ms
 5  217.30.200.202  4.880 ms
 6  185.1.62.76  7.902 ms
 7  1.1.1.1  8.114 ms
";

    const WINDOWS: &str = "
Tracing route to 1.1.1.1 over a maximum of 20 hops

  1    <1 ms    <1 ms    <1 ms  192.168.50.1
  2     3 ms     2 ms     4 ms  185.59.156.1
  3     *        *        *     Request timed out.
  4     8 ms     7 ms     9 ms  1.1.1.1

Trace complete.
";

    #[test]
    fn parses_unix() {
        let h = parse_unix(MACOS);
        assert_eq!(h.len(), 7);
        assert_eq!(h[0], TraceHop { ttl: 1, ip: Some("192.168.50.1".parse().unwrap()), rtt: Some(2.345) });
        assert_eq!(h[2], TraceHop { ttl: 3, ip: None, rtt: None });
        assert_eq!(h[6].ip, Some("1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn parses_windows() {
        let h = parse_windows(WINDOWS);
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].rtt, Some(0.5));
        assert_eq!(h[1], TraceHop { ttl: 2, ip: Some("185.59.156.1".parse().unwrap()), rtt: Some(2.0) });
        assert_eq!(h[2].ip, None);
    }

    #[test]
    fn parses_linux_with_annotation() {
        let h = parse_unix(" 1  10.0.0.1  0.512 ms\n 2  1.1.1.1  9.1 ms !Z\n");
        assert_eq!(h.len(), 2);
        assert_eq!(h[1].rtt, Some(9.1));
    }
}
