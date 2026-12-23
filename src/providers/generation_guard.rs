//! Detects degenerate, looping generations while a model response is still streaming.
//!
//! Some models (notably local reasoning models sampled at a low temperature) fall into a
//! loop and emit the same line hundreds of times until the output-token cap ends the
//! response. The loop is wasted time and tokens, and the truncated reply often carries no
//! tool call, so the turn ends without any work done.
//!
//! [`RepetitionDetector`] watches streamed text and reports when one substantial line has
//! been repeated too many times inside a bounded window. [`StreamGuard`] pairs one detector
//! for reasoning text with a more tolerant one for visible content (which may legitimately
//! be repetitive, such as code or tables). The SSE consumer aborts the stream when the
//! guard trips and returns a response with [`REPETITION_FINISH_REASON`], which the agent
//! runner turns into a corrective retry.
//!
//! The guard is configured process-wide with [`configure`] because the SSE consumers sit
//! below the provider constructors and have no per-request settings channel.

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;

/// `finish_reason` of a response whose stream was cut short because it was looping.
pub const REPETITION_FINISH_REASON: &str = "repetition";

/// Default number of times one line may repeat inside the window before the guard trips.
pub const DEFAULT_REPEAT_THRESHOLD: usize = 8;

/// Lines shorter than this (after normalisation) are ignored: short lines such as `}` or
/// `---` repeat legitimately.
const MIN_LINE_CHARS: usize = 40;

/// Number of most recent lines remembered per stream.
const WINDOW_LINES: usize = 400;

/// A line without a newline is treated as complete once it grows past this many characters,
/// so a loop of unbroken sentences is still seen.
const MAX_PENDING_LINE_CHARS: usize = 4096;

/// Visible content may be repetitive on purpose, so it gets a higher threshold than
/// reasoning text.
const CONTENT_THRESHOLD_FACTOR: usize = 2;

/// Longest excerpt of the repeated line kept in a [`RepetitionFinding`].
const EXCERPT_CHARS: usize = 100;

/// Process-wide guard configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardSettings {
    /// Whether streams are inspected at all.
    pub enabled: bool,
    /// Repetitions of one line that trip the guard for reasoning text.
    pub repeat_threshold: usize,
}

impl GuardSettings {
    /// Guard switched off. Used until [`configure`] runs (the config default turns it on).
    pub const DISABLED: Self = Self {
        enabled: false,
        repeat_threshold: DEFAULT_REPEAT_THRESHOLD,
    };
}

static SETTINGS: RwLock<GuardSettings> = RwLock::new(GuardSettings::DISABLED);

/// Replace the process-wide settings. Called once when the agent loop is built.
pub fn configure(settings: GuardSettings) {
    if let Ok(mut current) = SETTINGS.write() {
        *current = settings;
    }
}

/// The current process-wide settings.
pub fn settings() -> GuardSettings {
    SETTINGS
        .read()
        .map(|current| *current)
        .unwrap_or(GuardSettings::DISABLED)
}

/// A detected loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepetitionFinding {
    /// Start of the repeated line, for logs.
    pub excerpt: String,
    /// How many times the line has been seen inside the window.
    pub repetitions: usize,
}

/// Counts repeated lines in one stream of text, using a bounded window of recent lines.
#[derive(Debug)]
pub struct RepetitionDetector {
    threshold: usize,
    pending: String,
    window: VecDeque<String>,
    counts: HashMap<String, usize>,
}

impl RepetitionDetector {
    /// A detector that trips when one line is seen `threshold` times. A threshold below 2
    /// is raised to 2, because a single occurrence is never a repetition.
    pub fn new(threshold: usize) -> Self {
        Self {
            threshold: threshold.max(2),
            pending: String::new(),
            window: VecDeque::new(),
            counts: HashMap::new(),
        }
    }

    /// Feed the next streamed fragment. Returns a finding as soon as a completed line
    /// reaches the threshold.
    pub fn push(&mut self, fragment: &str) -> Option<RepetitionFinding> {
        for character in fragment.chars() {
            if character == '\n' {
                let line = std::mem::take(&mut self.pending);
                if let Some(finding) = self.record_line(&line) {
                    return Some(finding);
                }
            } else {
                self.pending.push(character);
                if self.pending.chars().count() >= MAX_PENDING_LINE_CHARS {
                    let line = std::mem::take(&mut self.pending);
                    if let Some(finding) = self.record_line(&line) {
                        return Some(finding);
                    }
                }
            }
        }
        None
    }

    fn record_line(&mut self, raw_line: &str) -> Option<RepetitionFinding> {
        let line = normalise_line(raw_line);
        if line.chars().count() < MIN_LINE_CHARS {
            return None;
        }
        if self.window.len() == WINDOW_LINES
            && let Some(evicted) = self.window.pop_front()
            && let Some(count) = self.counts.get_mut(&evicted)
        {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&evicted);
            }
        }
        let repetitions = {
            let count = self.counts.entry(line.clone()).or_insert(0);
            *count += 1;
            *count
        };
        self.window.push_back(line.clone());
        (repetitions >= self.threshold).then(|| RepetitionFinding {
            excerpt: line.chars().take(EXCERPT_CHARS).collect(),
            repetitions,
        })
    }
}

/// Trim, collapse runs of whitespace and lowercase, so cosmetic differences between
/// repeats do not hide a loop.
fn normalise_line(line: &str) -> String {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Which part of a streamed response a fragment belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPart {
    /// Hidden reasoning text.
    Reasoning,
    /// Visible answer text.
    Content,
}

/// Guards one streamed response: separate detectors for reasoning and visible content.
#[derive(Debug)]
pub struct StreamGuard {
    reasoning: RepetitionDetector,
    content: RepetitionDetector,
}

impl StreamGuard {
    /// A guard for `settings`, or `None` when the guard is disabled.
    pub fn from_settings(settings: GuardSettings) -> Option<Self> {
        settings.enabled.then(|| Self {
            reasoning: RepetitionDetector::new(settings.repeat_threshold),
            content: RepetitionDetector::new(
                settings
                    .repeat_threshold
                    .saturating_mul(CONTENT_THRESHOLD_FACTOR),
            ),
        })
    }

    /// A guard for the current process-wide settings.
    pub fn from_current_settings() -> Option<Self> {
        Self::from_settings(settings())
    }

    /// Feed a streamed fragment of `part`.
    pub fn observe(&mut self, part: StreamPart, fragment: &str) -> Option<RepetitionFinding> {
        match part {
            StreamPart::Reasoning => self.reasoning.push(fragment),
            StreamPart::Content => self.content.push(fragment),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOOP_LINE: &str =
        "Let me use `strings` to find the wgmma operand format in the ptxas binary.";

    fn feed_lines(
        detector: &mut RepetitionDetector,
        line: &str,
        times: usize,
    ) -> Option<RepetitionFinding> {
        (0..times).find_map(|_| detector.push(&format!("{line}\n")))
    }

    #[test]
    fn trips_when_a_long_line_repeats_to_the_threshold() {
        let mut detector = RepetitionDetector::new(8);
        let finding = feed_lines(&mut detector, LOOP_LINE, 8).expect("loop detected");
        assert_eq!(finding.repetitions, 8);
        assert!(finding.excerpt.starts_with("let me use `strings`"));
    }

    #[test]
    fn stays_quiet_below_the_threshold() {
        let mut detector = RepetitionDetector::new(8);
        assert!(feed_lines(&mut detector, LOOP_LINE, 7).is_none());
    }

    #[test]
    fn ignores_short_lines() {
        let mut detector = RepetitionDetector::new(3);
        assert!(feed_lines(&mut detector, "}", 50).is_none());
        assert!(feed_lines(&mut detector, "return Ok(());", 50).is_none());
    }

    #[test]
    fn sees_a_line_split_across_many_fragments() {
        let mut detector = RepetitionDetector::new(4);
        let mut finding = None;
        for _ in 0..4 {
            for piece in LOOP_LINE.as_bytes().chunks(5) {
                finding = finding.or(detector.push(std::str::from_utf8(piece).unwrap()));
            }
            finding = finding.or(detector.push("\n"));
        }
        assert_eq!(finding.map(|found| found.repetitions), Some(4));
    }

    #[test]
    fn cosmetic_differences_do_not_hide_a_loop() {
        let mut detector = RepetitionDetector::new(3);
        let first = detector.push(&format!("{LOOP_LINE}\n"));
        let second = detector.push(&format!("  {}  \n", LOOP_LINE.to_uppercase()));
        let third = detector.push(&format!("{}\n", LOOP_LINE.replace(' ', "   ")));
        assert!(first.is_none() && second.is_none());
        assert_eq!(third.map(|found| found.repetitions), Some(3));
    }

    #[test]
    fn distinct_lines_never_trip() {
        let mut detector = RepetitionDetector::new(3);
        for index in 0..1000 {
            let line = format!("This is a perfectly distinct reasoning sentence number {index}\n");
            assert!(detector.push(&line).is_none());
        }
    }

    #[test]
    fn repeats_outside_the_window_are_forgotten() {
        let mut detector = RepetitionDetector::new(3);
        assert!(feed_lines(&mut detector, LOOP_LINE, 2).is_none());
        for index in 0..(WINDOW_LINES + 10) {
            let filler =
                format!("Unrelated filler line with enough characters to count, {index}\n");
            assert!(detector.push(&filler).is_none());
        }
        // The two earlier occurrences have been evicted, so one more is not a third.
        assert!(detector.push(&format!("{LOOP_LINE}\n")).is_none());
    }

    #[test]
    fn an_unbroken_run_of_text_is_chunked_into_lines() {
        let mut detector = RepetitionDetector::new(2);
        let long_unit: String = "x".repeat(MAX_PENDING_LINE_CHARS);
        let finding = detector
            .push(&long_unit)
            .or_else(|| detector.push(&long_unit));
        assert_eq!(finding.map(|found| found.repetitions), Some(2));
    }

    #[test]
    fn threshold_is_never_below_two() {
        let mut detector = RepetitionDetector::new(0);
        assert!(feed_lines(&mut detector, LOOP_LINE, 1).is_none());
        assert!(feed_lines(&mut detector, LOOP_LINE, 1).is_some());
    }

    #[test]
    fn disabled_settings_build_no_guard() {
        assert!(StreamGuard::from_settings(GuardSettings::DISABLED).is_none());
    }

    #[test]
    fn content_is_given_a_higher_threshold_than_reasoning() {
        let settings = GuardSettings {
            enabled: true,
            repeat_threshold: 3,
        };
        let mut guard = StreamGuard::from_settings(settings).expect("enabled");
        let line = format!("{LOOP_LINE}\n");
        let reasoning_trip = (0..3).find_map(|_| guard.observe(StreamPart::Reasoning, &line));
        assert!(reasoning_trip.is_some());

        let mut guard = StreamGuard::from_settings(settings).expect("enabled");
        assert!((0..5).all(|_| guard.observe(StreamPart::Content, &line).is_none()));
        assert!(guard.observe(StreamPart::Content, &line).is_some());
    }

    #[test]
    fn reasoning_and_content_are_counted_separately() {
        let settings = GuardSettings {
            enabled: true,
            repeat_threshold: 4,
        };
        let mut guard = StreamGuard::from_settings(settings).expect("enabled");
        let line = format!("{LOOP_LINE}\n");
        for _ in 0..3 {
            assert!(guard.observe(StreamPart::Reasoning, &line).is_none());
            assert!(guard.observe(StreamPart::Content, &line).is_none());
        }
    }

    #[test]
    fn real_loop_from_a_benchmark_log_is_caught_early() {
        // Lines taken from a Terminal-Bench run where the model repeated these 609, 402 and
        // 206 times. The guard must trip long before that.
        let cycle = [
            "Let me use `strings` to find the wgmma operand format in the ptxas binary.",
            "Actually, let me reconsider. Let me look at the PTX ISA for the wgmma instruction.",
            "Hmm, I keep going in circles. Let me take a completely different approach.",
        ];
        let mut detector = RepetitionDetector::new(DEFAULT_REPEAT_THRESHOLD);
        let mut lines_seen = 0usize;
        let tripped = (0..200).find_map(|_| {
            cycle.iter().find_map(|line| {
                lines_seen += 1;
                detector.push(&format!("{line}\n"))
            })
        });
        assert!(tripped.is_some());
        assert!(lines_seen <= DEFAULT_REPEAT_THRESHOLD * cycle.len());
    }

    #[test]
    fn real_reasoning_loop_from_a_custom_provider_log_is_caught_early() {
        // DeepSeek-V4.1-Flash looped on this paragraph ~3,000 times until the 32,768-token
        // output cap. Paragraphs are separated by blank lines, which must not hide the loop.
        let paragraph = "Let me look at the `kuzzle-sdk` `Kuzzle.js` `connect()` — no.\n\n";
        let mut detector = RepetitionDetector::new(DEFAULT_REPEAT_THRESHOLD);
        let paragraphs_until_trip = (1..=100).find(|_| detector.push(paragraph).is_some());
        assert_eq!(paragraphs_until_trip, Some(DEFAULT_REPEAT_THRESHOLD));
    }

    #[test]
    fn settings_round_trip_through_configure() {
        let before = settings();
        // Stays disabled so concurrently running stream tests are unaffected.
        let custom = GuardSettings {
            enabled: false,
            repeat_threshold: 11,
        };
        configure(custom);
        assert_eq!(settings(), custom);
        configure(before);
    }
}
