use serde::Serialize;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Sample {
    pub ts: i64,
    pub rtt: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct WindowStats {
    pub sent: u32,
    pub recv: u32,
    pub loss: f64,
    pub avg: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub median: Option<f64>,
    pub jitter: Option<f64>,
}

pub struct Series {
    pub samples: VecDeque<Sample>,
    cap: usize,
}

impl Series {
    pub fn new(cap: usize) -> Self {
        Self { samples: VecDeque::with_capacity(cap), cap }
    }

    pub fn push(&mut self, s: Sample) {
        if self.samples.len() == self.cap {
            self.samples.pop_front();
        }
        self.samples.push_back(s);
    }

    pub fn last(&self) -> Option<Sample> {
        self.samples.back().copied()
    }

    pub fn window(&self, from: i64, to: i64) -> WindowStats {
        window_stats(self.samples.iter().filter(|s| s.ts >= from && s.ts < to))
    }

    pub fn rtts_since(&self, from: i64) -> Vec<f64> {
        self.samples.iter().filter(|s| s.ts >= from).filter_map(|s| s.rtt).collect()
    }
}

pub fn window_stats<'a>(samples: impl Iterator<Item = &'a Sample>) -> WindowStats {
    let mut st = WindowStats::default();
    let mut rtts = Vec::new();
    let mut jitter_sum = 0.0;
    let mut jitter_n = 0u32;
    let mut prev: Option<f64> = None;
    for s in samples {
        st.sent += 1;
        if let Some(r) = s.rtt {
            st.recv += 1;
            rtts.push(r);
            if let Some(p) = prev {
                jitter_sum += (r - p).abs();
                jitter_n += 1;
            }
            prev = Some(r);
        }
    }
    if st.sent > 0 {
        st.loss = 100.0 * f64::from(st.sent - st.recv) / f64::from(st.sent);
    }
    if !rtts.is_empty() {
        st.avg = Some(rtts.iter().sum::<f64>() / rtts.len() as f64);
        rtts.sort_by(|a, b| a.total_cmp(b));
        st.min = rtts.first().copied();
        st.max = rtts.last().copied();
        st.median = Some(percentile(&rtts, 50.0));
    }
    if jitter_n > 0 {
        st.jitter = Some(jitter_sum / f64::from(jitter_n));
    }
    st
}

pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

// A loss seen at one hop but not on hops after it is the router rate-limiting
// ICMP to itself, not forwarding loss — so a hop's real loss is capped by every later hop.
pub fn effective_loss(losses: &[Option<f64>]) -> Vec<Option<f64>> {
    let mut out = vec![None; losses.len()];
    let mut floor: Option<f64> = None;
    for i in (0..losses.len()).rev() {
        if let Some(l) = losses[i] {
            let eff = floor.map_or(l, |f| l.min(f));
            out[i] = Some(eff);
            floor = Some(eff);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(ts: i64, rtt: Option<f64>) -> Sample {
        Sample { ts, rtt }
    }

    #[test]
    fn window_loss_and_jitter() {
        let v = [s(0, Some(10.0)), s(1, None), s(2, Some(14.0)), s(3, Some(12.0))];
        let st = window_stats(v.iter());
        assert_eq!(st.sent, 4);
        assert_eq!(st.recv, 3);
        assert!((st.loss - 25.0).abs() < 1e-9);
        assert_eq!(st.min, Some(10.0));
        assert_eq!(st.max, Some(14.0));
        assert_eq!(st.median, Some(12.0));
        assert_eq!(st.jitter, Some(3.0));
    }

    #[test]
    fn empty_window() {
        let st = window_stats([].iter());
        assert_eq!(st.sent, 0);
        assert_eq!(st.loss, 0.0);
        assert!(st.avg.is_none());
    }

    #[test]
    fn series_cap() {
        let mut se = Series::new(2);
        se.push(s(1, Some(1.0)));
        se.push(s(2, None));
        se.push(s(3, None));
        assert_eq!(se.samples.len(), 2);
        assert_eq!(se.samples.front().unwrap().ts, 2);
    }

    #[test]
    fn effective_loss_ignores_rate_limited_hop() {
        let l = [Some(0.0), Some(40.0), None, Some(0.0), Some(0.0)];
        assert_eq!(effective_loss(&l), vec![Some(0.0), Some(0.0), None, Some(0.0), Some(0.0)]);
    }

    #[test]
    fn effective_loss_keeps_forwarded_loss() {
        let l = [Some(0.0), Some(20.0), Some(30.0), Some(15.0)];
        assert_eq!(effective_loss(&l), vec![Some(0.0), Some(15.0), Some(15.0), Some(15.0)]);
    }
}
