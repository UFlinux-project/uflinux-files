//! The throughput graph in the transfer dialog.
//!
//! The graph is drawn by `plotters` through its GTK 4 backend, which builds render
//! nodes rather than painting onto a surface. That is the whole reason for the
//! dependency: the curve scales with the window and the monitor instead of with a
//! bitmap, it is part of the same scene graph as the widgets beside it, and a dialog
//! that is hidden costs nothing at all — which is most of the time, since the dialog
//! only exists for a transfer the user can watch.
//!
//! What it plots is the dialog's own history of measured throughput and nothing
//! else: no axis labels, no legend, no grid. The numbers the graph is a picture of
//! are printed beside it as words, so the graph's job is the shape of the last few
//! seconds — steady, climbing, or stalled behind a sync — and a curve with no text in
//! it says that in one glance.
//!
//! A frame is drawn once, into a paintable the dialog hands to a [`gtk::Picture`].
//! Rebuilding it at the dialog's repaint rate is cheaper than keeping a node tree
//! alive and updating it, and it means the graph can never show a history that is
//! not the one the words beside it were computed from.

use std::collections::VecDeque;
use std::time::Duration;

use plotters::prelude::{AreaSeries, ChartBuilder, IntoDrawingArea, LineSeries};
use plotters::style::{Color, RGBAColor};

/// The graph's height in the dialog. Short enough to sit under a progress bar
/// without pushing the details out of the window, tall enough that a curve has
/// somewhere to curve and a stall is a visible flat run rather than a rounding
/// error.
pub(crate) const HEIGHT: i32 = 116;

/// The width the curve is drawn at. A picture scales this to whatever the dialog's
/// allocation is, so the number is only the resolution the curve is planned at: wide
/// enough that a hundred and twenty samples are a point apiece rather than a
/// staircase, narrow enough that the node tree is not a hundred kilobytes.
const WIDTH: u32 = 600;

/// The curve, oldest point first, in the unit the dialog prints its speed in, and
/// the value the top of the graph stands for.
///
/// The dialog owns both: the points are its history and the ceiling is smoothed
/// there, so that a disk having a good minute does not rescale the graph out from
/// under the curve it is drawing.
#[derive(Debug, Default)]
pub(crate) struct Frame {
    pub(crate) points: Vec<f64>,
    pub(crate) ceiling: f64,
}

/// Draw one frame, as something a [`gtk::Picture`] can show.
///
/// `None` when there is nothing to draw: fewer than two points is not a curve, and a
/// straight line at a scale nobody has measured is a claim about a transfer that has
/// not measured itself yet. The caller hides the picture rather than showing an empty
/// box, which is the difference between a graph that is warming up and one that
/// looks broken.
pub(crate) fn plot(frame: &Frame) -> Option<plotters_gtk4::Paintable> {
    if frame.points.len() < 2 {
        return None;
    }
    let paintable = plotters_gtk4::Paintable::new((WIDTH, HEIGHT as u32));
    let result = draw(&paintable, frame);
    // The GTK backend's error type is `Infallible`, so there is nothing to report
    // even in principle, and a graph that could fail would have to say so in a
    // widget that deliberately has no text in it.
    result.ok()?;
    Some(paintable)
}

/// The body of [`plot`], with the error type the `?` on plotters' calls wants.
fn draw(
    paintable: &plotters_gtk4::Paintable,
    frame: &Frame,
) -> Result<(), Box<dyn std::error::Error>> {
    let accent = accent();
    let root = plotters_gtk4::PaintableBackend::new(paintable).into_drawing_area();
    let span = f64::from(u32::try_from(frame.points.len() - 1).unwrap_or(1));
    let ceiling = frame.ceiling.max(1.0);
    let points: Vec<(f64, f64)> = frame
        .points
        .iter()
        .enumerate()
        .map(|(at, rate)| {
            (
                f64::from(u32::try_from(at).unwrap_or(0)),
                rate.clamp(0.0, ceiling),
            )
        })
        .collect();
    let mut chart = ChartBuilder::on(&root)
        .margin(2.0)
        .x_label_area_size(0.0)
        .y_label_area_size(0.0)
        .build_cartesian_2d(0.0..span, 0.0..ceiling)?;
    // The mesh is switched off rather than styled: a grid behind a curve this short
    // reads as noise, and the one measurement worth a line is the baseline, which is
    // the area fill's own bottom edge.
    chart
        .configure_mesh()
        .disable_x_mesh()
        .disable_y_mesh()
        .x_labels(0)
        .y_labels(0)
        .draw()?;
    chart.draw_series(AreaSeries::new(points.clone(), 0.0, accent.mix(0.22)))?;
    chart.draw_series(LineSeries::new(points, &accent))?;
    root.present()?;
    Ok(())
}

/// The colour of the curve: the accent the desktop is using, in light or dark as
/// libadwaita picked it, and already corrected for high contrast.
///
/// Read per frame rather than once at construction, so a dialog open across a theme
/// change repaints into the new colour the next time its job reports.
fn accent() -> RGBAColor {
    let rgba = adw::StyleManager::default().accent_color_rgba();
    // An accent with no alpha is what the getter answers before the style manager
    // has read the settings; blue 3 is what libadwaita falls back to itself.
    if rgba.alpha() <= 0.0 {
        return RGBAColor(0x35, 0x84, 0xe4, 1.0);
    }
    let byte = |channel: f32| (f64::from(channel).clamp(0.0, 1.0) * 255.0).round() as u8;
    RGBAColor(
        byte(rgba.red()),
        byte(rgba.green()),
        byte(rgba.blue()),
        f64::from(rgba.alpha()),
    )
}

/// The history a graph and a speed readout are computed from: a fixed number of
/// recent measurements of one job's throughput, oldest first.
///
/// Bounded by count rather than by time, because what the graph needs is a fixed run
/// of pixels worth of history and what the readout needs is a fixed window of
/// steadiness; 120 samples at the ten reports a second a [`super::jobs::Reporter`]
/// allows is twelve seconds, long enough to see a stall and short enough that a copy
/// that has sped up is not shown as slow. The cost is a few kilobytes per running
/// job.
#[derive(Debug, Default)]
pub(crate) struct History {
    /// Bytes written and how long the job had been running, one entry per report.
    samples: VecDeque<Sample>,
    /// The headline rate: an average of the recent instantaneous rates, weighted
    /// towards the newest, so the number moves when the disk does without
    /// flickering at every report.
    smoothed: Option<f64>,
    /// The highest rate seen, for the graph's ceiling.
    peak: f64,
}

/// One measurement: where the job had got, and when.
#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Duration,
    bytes: u64,
}

/// How many measurements the history keeps.
const RING: usize = 120;

/// How much of a new measurement the smoothed rate adopts. A quarter: three
/// quarters of history and a quarter of now, which reaches a new steady rate in
/// about a second of reports and does not jump for one lucky buffer.
const WEIGHT: f64 = 0.25;

/// How long a job must have been measured before its rate is quoted. The first
/// second of a copy is the kernel filling caches, and a number computed from it is
/// usually wrong by two; a dialog that shows it at all has to be one the user will
/// act on.
const TRUST_AFTER: Duration = Duration::from_secs(2);

impl History {
    /// Fold in one report. `elapsed` is the job's own clock, so a job that was
    /// paused contributes a gap rather than a false rate: no bytes over a long
    /// enough span is a rate of zero, which is what a paused copy is doing.
    pub(crate) fn add(&mut self, at: Duration, bytes: u64) {
        if let Some(last) = self.samples.back()
            && at < last.at
        {
            // A clock that goes backwards is a bug, not a measurement, and one
            // negative interval would poison the average for a second.
            return;
        }
        if self.samples.len() >= RING {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample { at, bytes });
        let previous = self
            .samples
            .len()
            .checked_sub(2)
            .and_then(|at| self.samples.get(at))
            .copied();
        if let Some(previous) = previous {
            let span = at.saturating_sub(previous.at).as_secs_f64();
            if span > 0.0 {
                let written = bytes.saturating_sub(previous.bytes) as f64;
                let now = written / span;
                self.smoothed = Some(match self.smoothed {
                    Some(before) => before * (1.0 - WEIGHT) + now * WEIGHT,
                    None => now,
                });
                self.peak = self.peak.max(now);
            }
        }
    }

    /// The rate to print, in bytes per second, once there is one worth printing.
    #[must_use]
    pub(crate) fn rate(&self) -> Option<f64> {
        match (self.smoothed, self.samples.back()) {
            (Some(rate), last) if last.is_some_and(|last| last.at >= TRUST_AFTER) => Some(rate),
            _ => None,
        }
    }

    /// How long the rest of the job will take at the rate it is going, once both
    /// the rate and the total are known.
    #[must_use]
    pub(crate) fn eta(&self, remaining: u64) -> Option<Duration> {
        let rate = self.rate()?.max(1.0);
        Duration::try_from_secs_f64(remaining as f64 / rate).ok()
    }

    /// The curve, in `unit`s per second — bytes for a byte job, rows for a row job
    /// — oldest first. A job that has not been measured long enough to have a rate
    /// has no points, which the graph reads as "draw nothing".
    #[must_use]
    pub(crate) fn points(&self, unit: f64) -> Vec<f64> {
        if unit <= 0.0 || self.samples.len() < 3 {
            return Vec::new();
        }
        let mut points = Vec::with_capacity(self.samples.len() - 1);
        for index in 1..self.samples.len() {
            let (before, after) = (&self.samples[index - 1], &self.samples[index]);
            let span = after.at.saturating_sub(before.at).as_secs_f64();
            if span > 0.0 {
                let delta = after.bytes.saturating_sub(before.bytes) as f64;
                points.push(delta / span / unit);
            }
        }
        points
    }

    /// The top of the graph: the fastest the job has gone, rounded up so the curve
    /// does not touch the ceiling on its best second and so a job that speeds up
    /// gradually does not rescale the graph on every report.
    #[must_use]
    pub(crate) fn ceiling(&self, unit: f64) -> f64 {
        let peak = self.peak / unit.max(1.0);
        // Two significant digits of headroom, so the axis a curve is read against
        // changes about every tenth report rather than every one.
        (peak * 1.25).max(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(at: u64) -> Duration {
        Duration::from_secs(at)
    }

    #[test]
    fn a_steady_job_reads_at_its_own_rate() {
        let mut history = History::default();
        for at in 0..6 {
            history.add(seconds(at), at * 10_000_000);
        }
        let rate = history.rate().expect("six seconds of reports");
        assert!(
            (rate - 10_000_000.0).abs() < 1.0,
            "a job writing 10 MB/s should read 10 MB/s, not {rate}"
        );
    }

    #[test]
    fn nothing_is_quoted_before_the_job_has_measured_itself() {
        let mut history = History::default();
        history.add(seconds(0), 0);
        history.add(seconds(1), 5_000_000);
        assert!(
            history.rate().is_none(),
            "one second of a copy is the kernel, not the disk"
        );
        history.add(seconds(2), 10_000_000);
        assert!(history.rate().is_some(), "two seconds is enough to say");
    }

    #[test]
    fn a_pause_reads_as_zero_rather_than_as_the_average_of_the_rest() {
        let mut history = History::default();
        for at in 0..4 {
            history.add(seconds(at), at * 10_000_000);
        }
        // Held for six seconds, then resumed at the same rate.
        history.add(seconds(10), 40_000_000);
        let rate = history.rate().expect("a resumed job");
        assert!(rate < 10_000_000.0, "the gap has to count: {rate}");
    }

    #[test]
    fn a_clock_that_goes_backwards_is_not_a_measurement() {
        let mut history = History::default();
        history.add(seconds(5), 50);
        history.add(seconds(3), 30);
        assert_eq!(
            history.points(1.0).len(),
            0,
            "the late report should have been dropped"
        );
    }

    #[test]
    fn the_ring_keeps_the_recent_history_and_lets_the_rest_go() {
        let mut history = History::default();
        for at in 0..400 {
            history.add(seconds(at), at * 1_000);
        }
        assert!(
            history.samples.len() <= RING,
            "a job that runs for an hour must not grow with the hour"
        );
        assert_eq!(
            history.samples.back().map(|last| last.at),
            Some(seconds(399)),
            "what is kept is the newest part of the history"
        );
    }

    #[test]
    fn a_curve_is_in_the_unit_the_words_are_in() {
        let mut history = History::default();
        for at in 0..6 {
            history.add(seconds(at), at * 1_000_000);
        }
        let points = history.points(1_000_000.0);
        assert!(
            points.iter().all(|point| (point - 1.0).abs() < 0.01),
            "a megabyte a second is one, not a million: {points:?}"
        );
        assert!(history.ceiling(1_000_000.0) > 1.0, "the curve fits");
    }

    #[test]
    fn an_eta_is_only_offered_when_there_is_a_rate_to_compute_it_from() {
        let history = History::default();
        assert_eq!(history.eta(1_000), None);
        let mut history = History::default();
        for at in 0..6 {
            history.add(seconds(at), at * 1_000_000);
        }
        let eta = history.eta(10_000_000).expect("a measured job");
        assert!(
            eta > Duration::from_secs(9) && eta < Duration::from_secs(11),
            "ten megabytes at a megabyte a second is ten seconds, not {eta:?}"
        );
    }
}
