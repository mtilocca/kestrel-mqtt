//! Which publisher talks on which topic, and who listens to what.
//!
//! ```text
//!   fanout   N publishers ─► K topics (default 1) ─► M subscribers, each gets every message
//!   fanin    N publishers, one topic each (or K) ─► M subscribers on `#` (default 1)
//!   pair     publisher i ─► its own topic ─► subscriber i   (N must equal M)
//! ```

use clap::ValueEnum;

/// The traffic shape (`--scenario`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Scenario {
    /// One topic, every subscriber receives every message.
    Fanout,
    /// Publishers on their own topics, one wildcard subscriber.
    Fanin,
    /// Publisher i to subscriber i, a topic each.
    Pair,
}

impl Scenario {
    /// The name used in output files.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Fanout => "fanout",
            Self::Fanin => "fanin",
            Self::Pair => "pair",
        }
    }
}

/// The topics for one run.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Topic of each publisher.
    pub publish_topics: Vec<String>,
    /// Filters of each subscriber.
    pub subscribe_filters: Vec<Vec<String>>,
    /// How many copies of each published message the broker should deliver.
    pub deliveries_per_message: u64,
}

/// Works out the topics under `prefix` (unique per run, so a broker with
/// leftover state or a second benchmark can't mix messages in).
///
/// # Errors
/// A sentence for the user when the numbers don't fit the scenario.
pub fn plan(
    scenario: Scenario,
    publishers: usize,
    subscribers: usize,
    topics: usize,
    prefix: &str,
) -> Result<Plan, String> {
    if publishers == 0 || subscribers == 0 {
        return Err("--publishers and --subscribers must be at least 1".to_owned());
    }
    match scenario {
        Scenario::Fanout => {
            let k = topics.max(1);
            let publish_topics = (0..publishers)
                .map(|i| format!("{prefix}/t{}", i % k))
                .collect();
            let filter = if k == 1 {
                format!("{prefix}/t0")
            } else {
                format!("{prefix}/+")
            };
            Ok(Plan {
                publish_topics,
                subscribe_filters: vec![vec![filter]; subscribers],
                deliveries_per_message: subscribers as u64,
            })
        }
        Scenario::Fanin => {
            let k = if topics == 0 { publishers } else { topics };
            Ok(Plan {
                publish_topics: (0..publishers)
                    .map(|i| format!("{prefix}/p{}", i % k))
                    .collect(),
                subscribe_filters: vec![vec![format!("{prefix}/#")]; subscribers],
                deliveries_per_message: subscribers as u64,
            })
        }
        Scenario::Pair => {
            if publishers != subscribers {
                return Err(format!(
                    "the pair scenario needs as many subscribers as publishers \
                     (got {publishers} publishers, {subscribers} subscribers)"
                ));
            }
            let topics: Vec<String> = (0..publishers)
                .map(|i| format!("{prefix}/pair{i}"))
                .collect();
            Ok(Plan {
                subscribe_filters: topics.iter().map(|t| vec![t.clone()]).collect(),
                publish_topics: topics,
                deliveries_per_message: 1,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fanout_one_topic_everyone_listens() {
        let plan = plan(Scenario::Fanout, 3, 4, 0, "b/x").unwrap();
        assert_eq!(plan.publish_topics, vec!["b/x/t0"; 3]);
        assert_eq!(plan.subscribe_filters.len(), 4);
        assert_eq!(plan.subscribe_filters[0], vec!["b/x/t0"]);
        assert_eq!(plan.deliveries_per_message, 4);
    }

    #[test]
    fn fanout_with_several_topics_uses_a_wildcard() {
        let plan = plan(Scenario::Fanout, 4, 2, 2, "b/x").unwrap();
        assert_eq!(
            plan.publish_topics,
            ["b/x/t0", "b/x/t1", "b/x/t0", "b/x/t1"]
        );
        assert_eq!(plan.subscribe_filters[1], vec!["b/x/+"]);
    }

    #[test]
    fn fanin_gives_each_publisher_a_topic() {
        let plan = plan(Scenario::Fanin, 3, 1, 0, "b/x").unwrap();
        assert_eq!(plan.publish_topics, ["b/x/p0", "b/x/p1", "b/x/p2"]);
        assert_eq!(plan.subscribe_filters, vec![vec!["b/x/#".to_owned()]]);
        assert_eq!(plan.deliveries_per_message, 1);
    }

    #[test]
    fn pair_matches_publisher_and_subscriber() {
        let plan = plan(Scenario::Pair, 2, 2, 0, "b/x").unwrap();
        assert_eq!(plan.publish_topics[1], "b/x/pair1");
        assert_eq!(plan.subscribe_filters[1], vec!["b/x/pair1"]);
        assert_eq!(plan.deliveries_per_message, 1);
        assert!(super::plan(Scenario::Pair, 2, 3, 0, "b/x").is_err());
    }

    #[test]
    fn zero_clients_are_refused() {
        assert!(plan(Scenario::Fanout, 0, 1, 0, "p").is_err());
    }
}
