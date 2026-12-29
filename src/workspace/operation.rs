// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this file,
// You can obtain one at http://mozilla.org/MPL/2.0/.

//! Compile and simulate operations, and the merging of queued requests.
//!
//! A new request joins the last queued operation if [`Operation::merges_with`] allows it.
//! Only simulate operations with different run options or seeds stay separate.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;

use super::RequestTag;
use crate::runner::SimulationRequest;

/// A workspace operation: a compile, or a simulate operation, which compiles first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Operation {
    /// Compile the testbenches.
    Compile {
        /// The tags of the merged requests.
        tags: Vec<RequestTag>,
        /// The maximum number of processes that the operation runs at once; `None` sets no limit of
        /// its own.
        max_parallel: Option<NonZeroUsize>,
    },
    /// Compile the testbenches, then run the testcases matching `requests`.
    Simulate {
        /// The merged requests, one per pattern.
        requests: Vec<SimulationRequest>,
        /// The tags of the merged requests.
        tags: Vec<RequestTag>,
        /// The maximum number of processes that the operation runs at once; `None` sets no limit of
        /// its own.
        max_parallel: Option<NonZeroUsize>,
        /// The maximum number of simulation threads that the operation uses at once; `None` sets no
        /// limit of its own.
        threads: Option<NonZeroU32>,
    },
}

/// The parts that only a simulate operation has: its requests and its thread limit.
type SimulationParts = (Vec<SimulationRequest>, Option<NonZeroU32>);

impl Operation {
    /// Creates a compile operation with the tag and the process limit of its request.
    pub(super) fn compile(tag: Option<RequestTag>, max_parallel: Option<NonZeroUsize>) -> Self {
        Self::Compile {
            tags: tag.into_iter().collect(),
            max_parallel,
        }
    }

    /// Creates a simulate operation with the tag, the process limit, and the thread limit of its
    /// request.
    pub(super) fn simulate(
        requests: Vec<SimulationRequest>,
        tag: Option<RequestTag>,
        max_parallel: Option<NonZeroUsize>,
        threads: Option<NonZeroU32>,
    ) -> Self {
        Self::Simulate {
            requests: merge_requests(Vec::new(), requests),
            tags: tag.into_iter().collect(),
            max_parallel,
            threads,
        }
    }

    /// The tags of the merged requests.
    pub(super) fn tags(&self) -> &[RequestTag] {
        match self {
            Self::Compile { tags, .. } | Self::Simulate { tags, .. } => tags,
        }
    }

    /// The maximum number of processes that the operation runs at once; `None` sets no limit of its
    /// own.
    pub(super) const fn max_parallel(&self) -> Option<NonZeroUsize> {
        match self {
            Self::Compile { max_parallel, .. } | Self::Simulate { max_parallel, .. } => {
                *max_parallel
            },
        }
    }

    /// Removes `tag` from the tags of the merged requests.
    ///
    /// The testcases that the request asked for stay in a simulate operation.
    /// Merged requests can't be told apart anymore, and another one may have asked for the same
    /// testcases.
    pub(super) fn remove_tag(&mut self, tag: &RequestTag) {
        match self {
            Self::Compile { tags, .. } | Self::Simulate { tags, .. } => {
                tags.retain(|other| other != tag);
            },
        }
    }

    /// The patterns of a simulate operation, or `None` for a compile operation.
    pub(super) fn simulation_patterns(&self) -> Option<Vec<String>> {
        match self {
            Self::Compile { .. } => None,
            Self::Simulate { requests, .. } => Some(
                requests
                    .iter()
                    .map(|request| request.pattern.clone())
                    .collect(),
            ),
        }
    }

    /// The requests of a simulate operation, which are empty for a compile operation.
    pub(super) fn requests(&self) -> &[SimulationRequest] {
        match self {
            Self::Compile { .. } => &[],
            Self::Simulate { requests, .. } => requests,
        }
    }

    /// Splits the operation into the parts of a simulate operation, the tags, and the process
    /// limit.
    fn into_parts(
        self,
    ) -> (
        Option<SimulationParts>,
        Vec<RequestTag>,
        Option<NonZeroUsize>,
    ) {
        match self {
            Self::Compile { tags, max_parallel } => (None, tags, max_parallel),
            Self::Simulate {
                requests,
                tags,
                max_parallel,
                threads,
            } => (Some((requests, threads)), tags, max_parallel),
        }
    }

    /// Whether `later` may merge into this queued operation.
    ///
    /// Two simulate operations may only merge if all their requests have the same run options and
    /// seed choice.
    /// Otherwise, each runs as an operation of its own.
    /// A compile merges with any operation.
    pub(super) fn merges_with(&self, later: &Self) -> bool {
        let (
            Self::Simulate { requests, .. },
            Self::Simulate {
                requests: later_requests,
                ..
            },
        ) = (self, later)
        else {
            return true;
        };
        let mut all = requests.iter().chain(later_requests);
        all.next().is_none_or(|first| {
            all.all(|request| request.options == first.options && request.seed == first.seed)
        })
    }

    /// Merges a later operation into this queued one.
    ///
    /// The caller must first check [`merges_with`](Self::merges_with).
    ///
    /// Two compiles stay a compile, and anything with a simulate operation becomes one.
    /// The tags and requests of both are kept in the order in which they were first requested.
    /// Requests with the same pattern, run options, and seed choice become one, which runs in GUI
    /// mode if either of them does.
    /// The merged operation takes the smaller process and thread limits, so that it exceeds the
    /// limits of neither request.
    #[must_use]
    pub(super) fn merge(self, later: Self) -> Self {
        let (simulation, mut merged_tags, max_parallel) = self.into_parts();
        let (later_simulation, later_tags, later_max_parallel) = later.into_parts();
        for tag in later_tags {
            if !merged_tags.contains(&tag) {
                merged_tags.push(tag);
            }
        }
        let max_parallel = min_limit(max_parallel, later_max_parallel);
        let (requests, threads, later_requests, later_threads) =
            match (simulation, later_simulation) {
                (None, None) => {
                    return Self::Compile {
                        tags: merged_tags,
                        max_parallel,
                    };
                },
                (Some((requests, threads)), None) => (requests, threads, Vec::new(), None),
                (None, Some((requests, threads))) => (Vec::new(), None, requests, threads),
                (Some((requests, threads)), Some((later_requests, later_threads))) => {
                    (requests, threads, later_requests, later_threads)
                },
            };
        Self::Simulate {
            requests: merge_requests(requests, later_requests),
            tags: merged_tags,
            max_parallel,
            threads: min_limit(threads, later_threads),
        }
    }
}

/// Returns the smaller of two limits, where `None` means no limit.
fn min_limit<T: Ord>(limit: Option<T>, other: Option<T>) -> Option<T> {
    match (limit, other) {
        (Some(limit), Some(other)) => Some(limit.min(other)),
        (limit, None) | (None, limit) => limit,
    }
}

/// Appends `later` to `requests`.
///
/// Requests with the same pattern, run options, and seed choice become one.
fn merge_requests(
    mut requests: Vec<SimulationRequest>,
    later: Vec<SimulationRequest>,
) -> Vec<SimulationRequest> {
    for request in later {
        match requests.iter_mut().find(|existing| {
            existing.pattern == request.pattern
                && existing.options == request.options
                && existing.seed == request.seed
        }) {
            Some(existing) => existing.gui |= request.gui,
            None => requests.push(request),
        }
    }
    requests
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::SeedChoice;
    use crate::simulator::RunOptions;

    #[expect(clippy::unnecessary_wraps, reason = "requests take optional tags")]
    fn tag(name: &str) -> Option<RequestTag> {
        Some(RequestTag(name.to_owned()))
    }

    fn tags(names: &[&str]) -> Vec<RequestTag> {
        names
            .iter()
            .map(|name| RequestTag((*name).to_owned()))
            .collect()
    }

    fn requests(entries: &[(&str, bool)]) -> Vec<SimulationRequest> {
        entries
            .iter()
            .map(|&(pattern, gui)| SimulationRequest {
                pattern: pattern.to_owned(),
                gui,
                options: RunOptions::new(),
                seed: None,
            })
            .collect()
    }

    /// Returns the requests `entries` with the run options `{"opt-level": level}`.
    fn requests_at(level: &str, entries: &[(&str, bool)]) -> Vec<SimulationRequest> {
        let options = RunOptions::from_iter([("opt-level".to_owned(), level.into())]);
        requests(entries)
            .into_iter()
            .map(|request| SimulationRequest {
                options: options.clone(),
                ..request
            })
            .collect()
    }

    #[test]
    fn simulates_with_different_options_dont_merge() {
        let simulate = |requests| Operation::simulate(requests, tag("s"), None, None);
        let off = simulate(requests_at("off", &[("a", false)]));
        let full = simulate(requests_at("full", &[("b", false)]));
        let default = simulate(requests(&[("c", false)]));
        assert!(!off.merges_with(&full));
        assert!(!off.merges_with(&default));
        assert!(off.merges_with(&simulate(requests_at("off", &[("b", true)]))));
        assert!(default.merges_with(&simulate(requests(&[("a", false)]))));
        // A simulate operation without requests has no run options that could differ.
        assert!(simulate(Vec::new()).merges_with(&full));
        // Compiles merge with anything.
        assert!(off.merges_with(&Operation::compile(tag("c"), None)));
        assert!(Operation::compile(tag("c"), None).merges_with(&off));
        // An operation whose own requests have different options merges with no other simulate
        // operation.
        let mixed = simulate(
            requests_at("off", &[("a", false)])
                .into_iter()
                .chain(requests_at("full", &[("a", true)]))
                .collect(),
        );
        assert!(!mixed.merges_with(&off));
    }

    #[test]
    fn simulates_with_different_seeds_dont_merge() {
        let simulate = |requests| Operation::simulate(requests, tag("s"), None, None);
        let seeded = |seed: Option<SeedChoice>, entries| {
            requests(entries)
                .into_iter()
                .map(|request| SimulationRequest {
                    seed: seed.clone(),
                    ..request
                })
                .collect::<Vec<_>>()
        };
        let value = || Some(SeedChoice::Value("0123456789abcdef".to_owned()));
        let last = simulate(seeded(Some(SeedChoice::Last), &[("a", false)]));
        let fixed = simulate(seeded(value(), &[("a", false)]));
        let fresh = simulate(requests(&[("a", false)]));
        assert!(!last.merges_with(&fixed));
        assert!(!last.merges_with(&fresh));
        assert!(!fixed.merges_with(&fresh));
        // Operations with equal seeds merge, and so do their requests for the same pattern.
        let again = simulate(seeded(value(), &[("a", true)]));
        assert!(fixed.merges_with(&again));
        let Operation::Simulate { requests, .. } = fixed.merge(again) else {
            panic!("two simulates merge into a simulate");
        };
        assert_eq!(
            requests,
            vec![SimulationRequest {
                pattern: "a".to_owned(),
                gui: true,
                options: RunOptions::new(),
                seed: value(),
            }]
        );
    }

    #[test]
    fn requests_with_the_same_pattern_but_other_options_stay_apart() {
        let merged = Operation::simulate(
            requests_at("off", &[("a", false)])
                .into_iter()
                .chain(requests_at("full", &[("a", true)]))
                .chain(requests_at("off", &[("a", true)]))
                .collect(),
            None,
            None,
            None,
        );
        let Operation::Simulate { requests, .. } = merged else {
            panic!("not a simulate");
        };
        assert_eq!(
            requests,
            requests_at("off", &[("a", true)])
                .into_iter()
                .chain(requests_at("full", &[("a", true)]))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compiles_merge_into_a_compile() {
        let merged = Operation::compile(tag("a"), None)
            .merge(Operation::compile(None, None))
            .merge(Operation::compile(tag("b"), None))
            .merge(Operation::compile(tag("a"), None));
        assert_eq!(
            merged,
            Operation::Compile {
                tags: tags(&["a", "b"]),
                max_parallel: None,
            }
        );
        assert_eq!(merged.simulation_patterns(), None);
    }

    #[test]
    fn a_simulate_absorbs_compiles() {
        let threads = NonZeroU32::new(3);
        let simulate = Operation::simulate(requests(&[("x.*", false)]), tag("s"), None, threads);
        assert_eq!(
            Operation::compile(tag("c"), None).merge(simulate.clone()),
            Operation::Simulate {
                requests: requests(&[("x.*", false)]),
                tags: tags(&["c", "s"]),
                max_parallel: None,
                threads,
            }
        );
        assert_eq!(
            simulate.merge(Operation::compile(tag("c"), None)),
            Operation::Simulate {
                requests: requests(&[("x.*", false)]),
                tags: tags(&["s", "c"]),
                max_parallel: None,
                threads,
            }
        );
    }

    #[test]
    fn simulates_unite_requests_by_pattern() {
        let merged = Operation::simulate(
            requests(&[("a", false), ("b", true), ("a", false)]),
            None,
            None,
            None,
        )
        .merge(Operation::simulate(
            requests(&[("c", false), ("a", true), ("b", false)]),
            tag("t"),
            None,
            None,
        ));
        assert_eq!(
            merged,
            Operation::Simulate {
                requests: requests(&[("a", true), ("b", true), ("c", false)]),
                tags: tags(&["t"]),
                max_parallel: None,
                threads: None,
            }
        );
        assert_eq!(
            merged.simulation_patterns(),
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()])
        );
    }

    #[test]
    fn merges_keep_the_smallest_limit() {
        let limit = |n| NonZeroUsize::new(n);
        let merged = Operation::compile(tag("a"), limit(4))
            .merge(Operation::compile(tag("b"), None))
            .merge(Operation::simulate(
                requests(&[("x", false)]),
                tag("c"),
                limit(2),
                None,
            ))
            .merge(Operation::compile(tag("d"), limit(3)));
        assert_eq!(merged.max_parallel(), limit(2));
        assert_eq!(
            Operation::compile(None, None)
                .merge(Operation::compile(None, None))
                .max_parallel(),
            None
        );
        assert_eq!(
            Operation::compile(None, None)
                .merge(Operation::compile(None, limit(1)))
                .max_parallel(),
            limit(1)
        );
    }

    #[test]
    fn merges_keep_the_smallest_thread_limit() {
        let threads = |n| NonZeroU32::new(n);
        let simulate = |n| Operation::simulate(requests(&[("x", false)]), None, None, threads(n));
        let Operation::Simulate {
            threads: merged, ..
        } = simulate(4)
            .merge(Operation::simulate(requests(&[]), None, None, None))
            .merge(simulate(2))
            .merge(simulate(3))
        else {
            panic!("not a simulate");
        };
        assert_eq!(merged, threads(2));
    }
}
