use crate::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

const LOOKUP_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
const IODA_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HopInfo {
    pub scope: String,
    pub asn: Option<u32>,
    pub holder: Option<String>,
    pub prefix: Option<String>,
    pub ix: Option<String>,
}

impl HopInfo {
    pub fn path_key(&self) -> Option<String> {
        match (&self.ix, self.asn) {
            (Some(ix), _) => Some(format!("IX {ix}")),
            (None, Some(a)) => Some(format!("AS{a}")),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Neighbour {
    pub asn: u32,
    pub kind: String,
    pub power: u32,
    #[serde(default)]
    pub name: Option<String>,
}

pub fn scope_of(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            if v.is_private() || v.is_loopback() || v.is_link_local() {
                "private"
            } else if o[0] == 100 && (o[1] & 0xC0) == 64 {
                "cgnat"
            } else {
                "public"
            }
        }
        IpAddr::V6(v) => {
            if v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80 {
                "private"
            } else {
                "public"
            }
        }
    }
}

pub struct Lookup {
    http: reqwest::Client,
    cache: Mutex<HashMap<IpAddr, HopInfo>>,
    holders: Mutex<HashMap<u32, String>>,
    ioda: Mutex<HashMap<u32, (i64, Value)>>,
}

impl Lookup {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("netwidget/0.1")
            .build()
            .expect("http client");
        Self { http, cache: Mutex::default(), holders: Mutex::default(), ioda: Mutex::default() }
    }

    pub fn cached(&self, ip: IpAddr) -> Option<HopInfo> {
        self.cache.lock().unwrap().get(&ip).cloned()
    }

    pub async fn info(&self, ip: IpAddr, store: &Store, now: i64) -> Option<HopInfo> {
        if let Some(i) = self.cached(ip) {
            return Some(i);
        }
        let scope = scope_of(ip);
        let info = if scope != "public" {
            HopInfo { scope: scope.into(), ..Default::default() }
        } else if let Some(i) = store.get_lookup(&ip.to_string(), now - LOOKUP_TTL_MS).and_then(|s| serde_json::from_str(&s).ok()) {
            i
        } else {
            let i = self.fetch_info(ip).await?;
            store.put_lookup(&ip.to_string(), now, &serde_json::to_string(&i).unwrap_or_default());
            i
        };
        self.cache.lock().unwrap().insert(ip, info.clone());
        Some(info)
    }

    async fn get_json(&self, url: &str) -> Option<Value> {
        let r = self.http.get(url).send().await.map_err(|e| eprintln!("lookup {url}: {e}")).ok()?;
        r.error_for_status().ok()?.json::<Value>().await.ok()
    }

    async fn fetch_info(&self, ip: IpAddr) -> Option<HopInfo> {
        let d = self.get_json(&format!("https://stat.ripe.net/data/prefix-overview/data.json?resource={ip}")).await?;
        let d = &d["data"];
        let mut info = HopInfo { scope: "public".into(), ..Default::default() };
        if let Some(a) = d["asns"].as_array().and_then(|a| a.first()) {
            info.asn = a["asn"].as_u64().map(|v| v as u32);
            info.holder = a["holder"].as_str().map(String::from);
            info.prefix = d["resource"].as_str().map(String::from);
            return Some(info);
        }
        // Not announced in BGP: usually an IXP peering LAN, which PeeringDB knows.
        if ip.is_ipv4() {
            let p = self.get_json(&format!("https://www.peeringdb.com/api/netixlan?ipaddr4={ip}")).await?;
            if let Some(x) = p["data"].as_array().and_then(|a| a.first()) {
                info.ix = x["name"].as_str().map(String::from);
                info.asn = x["asn"].as_u64().map(|v| v as u32);
                if let Some(a) = info.asn {
                    info.holder = self.holder(a).await;
                }
            }
        }
        Some(info)
    }

    pub async fn holder(&self, asn: u32) -> Option<String> {
        if let Some(h) = self.holders.lock().unwrap().get(&asn) {
            return Some(h.clone());
        }
        let d = self.get_json(&format!("https://stat.ripe.net/data/as-overview/data.json?resource=AS{asn}")).await?;
        let h = d["data"]["holder"].as_str()?.to_string();
        self.holders.lock().unwrap().insert(asn, h.clone());
        Some(h)
    }

    pub async fn neighbours(&self, asn: u32) -> Option<Vec<Neighbour>> {
        let d = self.get_json(&format!("https://stat.ripe.net/data/asn-neighbours/data.json?resource=AS{asn}")).await?;
        let mut out = Vec::new();
        for n in d["data"]["neighbours"].as_array()? {
            out.push(Neighbour {
                asn: n["asn"].as_u64()? as u32,
                kind: n["type"].as_str().unwrap_or("").into(),
                power: n["power"].as_u64().unwrap_or(0) as u32,
                name: None,
            });
        }
        self.fill_names(&mut out).await;
        Some(out)
    }

    pub async fn fill_names(&self, list: &mut [Neighbour]) {
        for n in list.iter_mut().filter(|n| n.name.is_none()) {
            n.name = self.holder(n.asn).await;
        }
    }

    pub async fn ioda(&self, asn: u32, now: i64) -> Result<Value, String> {
        if let Some((ts, v)) = self.ioda.lock().unwrap().get(&asn) {
            if now - ts < IODA_TTL_MS {
                return Ok(v.clone());
            }
        }
        let until = now / 1000;
        let from = until - 24 * 3600;
        let base = "https://api.ioda.inetintel.cc.gatech.edu/v2";
        let raw = self
            .get_json(&format!("{base}/signals/raw/asn/{asn}?from={from}&until={until}"))
            .await
            .ok_or("IODA signals unavailable")?;
        let alerts = self
            .get_json(&format!("{base}/outages/alerts?entityType=asn&entityCode={asn}&from={from}&until={until}"))
            .await;
        let v = serde_json::json!({
            "asn": asn,
            "signals": parse_ioda_signals(&raw),
            "alerts": alerts.map(|a| parse_ioda_alerts(&a)).unwrap_or_default(),
        });
        self.ioda.lock().unwrap().insert(asn, (now, v.clone()));
        Ok(v)
    }
}

const IODA_SOURCES: [(&str, &str); 3] = [("bgp", "BGP"), ("ping-slash24", "Active probing"), ("merit-nt", "Telescope")];

fn parse_ioda_signals(raw: &Value) -> Vec<Value> {
    let list = match &raw["data"] {
        Value::Array(a) if a.first().is_some_and(Value::is_array) => a[0].as_array().cloned().unwrap_or_default(),
        Value::Array(a) => a.clone(),
        _ => vec![],
    };
    IODA_SOURCES
        .iter()
        .filter_map(|(src, label)| {
            let s = list.iter().find(|s| s["datasource"] == *src)?;
            let values: Vec<Option<f64>> = s["values"].as_array()?.iter().map(Value::as_f64).collect();
            Some(serde_json::json!({
                "source": src, "label": label,
                "from": s["from"], "step": s["step"], "values": values,
            }))
        })
        .collect()
}

fn parse_ioda_alerts(a: &Value) -> Vec<Value> {
    a["data"]
        .as_array()
        .map(|v| {
            v.iter()
                .map(|x| {
                    serde_json::json!({
                        "time": x["time"], "source": x["datasource"], "level": x["level"],
                        "value": x["value"], "history": x["historyValue"],
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes() {
        assert_eq!(scope_of("192.168.50.1".parse().unwrap()), "private");
        assert_eq!(scope_of("100.72.1.1".parse().unwrap()), "cgnat");
        assert_eq!(scope_of("100.128.1.1".parse().unwrap()), "public");
        assert_eq!(scope_of("185.59.156.1".parse().unwrap()), "public");
        assert_eq!(scope_of("fe80::1".parse().unwrap()), "private");
    }

    #[test]
    fn ioda_signals_nested_shape() {
        let raw = serde_json::json!({"data": [[
            {"datasource": "bgp", "from": 1, "step": 300, "values": [320, null]},
            {"datasource": "ping-slash24-loss", "values": [[{"x": 1}]]},
            {"datasource": "ping-slash24", "from": 1, "step": 600, "values": [276]}
        ]]});
        let s = parse_ioda_signals(&raw);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0]["source"], "bgp");
        assert_eq!(s[0]["values"], serde_json::json!([320.0, null]));
        assert_eq!(s[1]["label"], "Active probing");
    }

    #[test]
    fn path_key_prefers_ix() {
        let i = HopInfo { scope: "public".into(), asn: Some(13335), ix: Some("Giganet".into()), ..Default::default() };
        assert_eq!(i.path_key().as_deref(), Some("IX Giganet"));
    }
}
