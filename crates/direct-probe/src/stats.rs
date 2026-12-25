//! Durations and success counts of one kind of read.

use std::time::Duration;

#[derive(Debug, Default)]
pub struct Series {
    ok: Vec<Duration>,
    failed: Vec<String>,
}

impl Series {
    pub fn record(&mut self, result: Result<Duration, String>) {
        match result {
            Ok(took) => self.ok.push(took),
            Err(why) => self.failed.push(why),
        }
    }

    pub fn succeeded(&self) -> usize {
        self.ok.len()
    }

    fn attempts(&self) -> usize {
        self.ok.len() + self.failed.len()
    }

    /// The value below which `percent` of the successful reads lie (nearest rank).
    fn percentile(&self, percent: usize) -> Option<Duration> {
        let mut sorted = self.ok.clone();
        sorted.sort_unstable();
        let rank = (sorted.len() * percent).div_ceil(100).max(1);
        sorted.get(rank - 1).copied()
    }

    pub fn line(&self, name: &str) -> String {
        let ms = |percent| self.percentile(percent).map_or("-".into(), |took| took.as_millis().to_string());
        let mut line = format!("{name:<12} ok {}/{}", self.ok.len(), self.attempts());
        if !self.ok.is_empty() {
            line += &format!("  ms: min {} median {} p90 {} max {}", ms(0), ms(50), ms(90), ms(100));
        }
        let mut reasons: Vec<_> = self.failed.clone();
        reasons.sort_unstable();
        reasons.dedup();
        for reason in &reasons {
            line += &format!("  {reason} x{}", self.failed.iter().filter(|why| **why == *reason).count());
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_gives_counts_percentiles_and_reasons() {
        let mut series = Series::default();
        assert_eq!(series.line("tree").trim_end(), "tree         ok 0/0");
        for ms in [40, 10, 30, 20] {
            series.record(Ok(Duration::from_millis(ms)));
        }
        series.record(Err("timeout".into()));
        series.record(Err("timeout".into()));
        assert_eq!(series.line("tree"), "tree         ok 4/6  ms: min 10 median 20 p90 40 max 40  timeout x2");
    }
}
