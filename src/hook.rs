//! The hook itself, and the whole-repo run built from the same parts: guard,
//! fix, stage, check, and say one thing about it.
//!
//! The shape is inherited from the bash script this replaces, and the reason
//! for it is that a hook which prints on success trains people to stop reading
//! it. A clean run gets exactly one line; a failing run gets the failing
//! tools' output and nothing else.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::cli::Outcome;
use crate::config::{Config, Mode, Phase, Selection, Step};
use crate::report::{RunRecord, StepRecord};
use crate::runner::{Job, StepResult};
use crate::venv::Venv;
use crate::{clock, git, runner, timelog, venv};

/// What both runs need before they look at any file: where the repository
/// is, what to run in it, and a venv that passed the guard.
struct Prepared {
    root: PathBuf,
    git_dir: PathBuf,
    config: Config,
    venv: Venv,
}

/// Find the repository, resolve the configuration for `mode` narrowed to
/// `selection`, and guard the venv. `None` means the guard refused and has
/// already said why on stderr.
fn prepare(start: &Path, mode: Mode, selection: &Selection) -> Result<Option<Prepared>> {
    let root = git::repo_root(start)?;
    // Where git keeps this repository's metadata, which is not `<root>/.git`
    // when the run is happening in a linked worktree.
    let git_dir = git::common_dir(&root)?;
    let config = Config::resolve(&root, &git_dir)?.for_mode(mode).selecting(selection)?;

    // The guard comes before the file list, as it does in the bash version: a
    // repo whose venv is missing is misconfigured whether or not this
    // particular commit happens to touch Python.
    match venv::guard(&root) {
        Ok(venv) => Ok(Some(Prepared { root, git_dir, config, venv })),
        Err(err) => {
            eprintln!("{err}");
            Ok(None)
        }
    }
}

/// Run the hook for the repository containing `start`.
///
/// The verdict goes to `out`; everything else — guard failures, check output,
/// warnings — goes to stderr, so `madoqua run` stays pipeable.
pub fn run(start: &Path, out: &mut impl Write) -> Result<Outcome> {
    let started = Instant::now();
    let Some(Prepared { root, git_dir, config, venv }) =
        prepare(start, Mode::Commit, &Selection::default())?
    else {
        return Ok(Outcome::FindingsReported);
    };

    let staged = git::staged_files(&root)?;
    let fixes = jobs(&config.fix, &staged);
    let checks = jobs(&config.check, &staged);
    if fixes.is_empty() && checks.is_empty() {
        // Nothing to say, and nothing worth logging: an empty run would
        // dominate the percentiles of every repo that also commits prose.
        return Ok(Outcome::Clean);
    }
    let file_count = covered(&staged, fixes.iter().chain(&checks)).len();

    // Only what a fixer ran on: re-adding a file nothing rewrote would stage
    // edits the developer deliberately left out of this commit.
    let rewritten = covered(&staged, &fixes);
    let mut steps = runner::run_fixes(&root, &fixes, &venv.env);
    git::add(&root, &rewritten).context("cannot re-stage the files the fixers rewrote")?;

    steps.extend(runner::run_checks(&root, &checks, &venv.env));

    let total = started.elapsed();
    write_log(&root, &git_dir, &config, file_count, &steps, venv.auto_activated, total);

    let run = Ran { mode: Mode::Commit, files: file_count, total, steps: &steps };
    verdict(out, &run, venv.auto_activated, config.timeout_warn_pct)
}

/// Check the whole repository containing `start`: every check, as if every
/// file in it were staged, and nothing fixed, staged or logged.
///
/// "Every file" is what a commit could contain — tracked files and untracked
/// ones git does not ignore, minus those deleted from the working tree — so a
/// new file is checked before anyone remembers to `git add` it.
///
/// `selection` narrows the checks to the ones the command line asked for;
/// the default is all of them.
///
/// Not logged: the timing log answers "is my hook getting slow", and a run of
/// the whole test suite in it would swamp the percentiles that question is
/// asked of.
pub fn check(start: &Path, selection: &Selection, out: &mut impl Write) -> Result<Outcome> {
    let started = Instant::now();
    let Some(Prepared { root, config, venv, .. }) = prepare(start, Mode::Full, selection)? else {
        return Ok(Outcome::FindingsReported);
    };

    let files = git::repo_files(&root)?;
    let checks = jobs(&config.check, &files);
    let file_count = covered(&files, &checks).len();
    let steps = runner::run_checks(&root, &checks, &venv.env);

    let run = Ran { mode: Mode::Full, files: file_count, total: started.elapsed(), steps: &steps };
    verdict(out, &run, venv.auto_activated, config.timeout_warn_pct)
}

/// What a run did, as the verdict describes it.
struct Ran<'a> {
    mode: Mode,
    files: usize,
    total: Duration,
    steps: &'a [StepResult],
}

/// Say how the run went: the one line on stdout when nothing blocks, the
/// failing tools on stderr when something does.
///
/// An advisory step is on stderr either way when it failed or printed
/// anything — it is information, not the verdict — and is named in the one
/// line, so a clean run cannot read as though there was nothing to see.
///
/// A step that finished but used `warn_pct` percent or more of its timeout
/// is warned about on stderr too, pass or fail: it is the step that will time
/// out next, and a warning now is cheaper than a timeout under pressure.
fn verdict(
    out: &mut impl Write,
    run: &Ran<'_>,
    venv_auto_activated: bool,
    warn_pct: u8,
) -> Result<Outcome> {
    let steps = run.steps;
    let reported: Vec<&StepResult> =
        steps.iter().filter(|step| blocks(step) || is_shown(step)).collect();
    eprint!("{}", failure_report(&reported));
    eprint!("{}", budget_warnings(steps, warn_pct));

    if steps.iter().any(blocks) {
        return Ok(Outcome::FindingsReported);
    }
    writeln!(out, "{}", success_line(run.mode, run.files, run.total, steps, venv_auto_activated))
        .context("cannot write to stdout")?;
    Ok(Outcome::Clean)
}

/// Whether a step that ran to completion used at least `pct` percent of its
/// timeout. A step with no timeout has no budget to near, a step that timed
/// out is already reported as a failure, and `0` turns the warning off.
fn near_budget(step: &StepResult, pct: u8) -> bool {
    let Some(limit) = step.timeout else { return false };
    pct > 0
        && !step.timed_out
        && !step.could_not_start()
        && step.duration.as_millis() * 100 >= limit.as_millis() * u128::from(pct)
}

/// The stderr lines for every step that came close to its timeout, each with
/// the step's `slow_hint` — or, without one, where to write it.
fn budget_warnings(steps: &[StepResult], pct: u8) -> String {
    let mut out = String::new();
    for step in steps.iter().filter(|step| near_budget(step, pct)) {
        let limit = step.timeout.unwrap_or_default();
        let used = step.duration.as_millis() * 100 / limit.as_millis().max(1);
        let _ = writeln!(
            out,
            "madoqua: {} took {} of its {}s budget ({used}%)",
            step.name,
            seconds(step.duration),
            limit.as_secs()
        );
        out.push_str(&slow_hint_line(step));
    }
    out
}

/// What to do about a slow step: its `slow_hint`, or a pointer to the key
/// that would have given one.
fn slow_hint_line(step: &StepResult) -> String {
    match &step.slow_hint {
        Some(hint) => format!("madoqua: to find the slow part: {hint}\n"),
        None => format!(
            "madoqua: set `slow_hint` on `{}` to say here how to find the slow part\n",
            step.name
        ),
    }
}

/// The steps that have something to run on, each with its share of `files`
/// — the staged files in the hook, every file in the full run. A step whose
/// `on` matched nothing is left out entirely: it is not run, not logged and
/// not named in the verdict.
fn jobs<'a>(steps: &'a [Step], files: &[String]) -> Vec<Job<'a>> {
    steps
        .iter()
        .map(|step| Job { step, files: step.select(files) })
        .filter(|job| !job.files.is_empty())
        .collect()
}

/// The files at least one of `jobs` runs on, in the order of `files`.
fn covered<'a>(files: &[String], jobs: impl IntoIterator<Item = &'a Job<'a>>) -> Vec<String> {
    // A set rather than a scan per job: the full run asks this of every file
    // in the repository.
    let used: HashSet<&str> =
        jobs.into_iter().flat_map(|job| job.files.iter().map(String::as_str)).collect();
    files.iter().filter(|path| used.contains(path.as_str())).cloned().collect()
}

/// Whether a step is a reason to refuse the commit.
///
/// A fixer that exits non-zero is not: `ruff check --fix` exits non-zero for
/// what it could not fix, and the check that follows is about to say so. A
/// fixer that *never ran* is, because no check is going to report it — a
/// missing `ruff format` leaves `ruff check` perfectly happy, and the commit
/// would record unformatted code under a verdict claiming it was formatted.
///
/// A check that is not `blocking` never is: it is reported and the run passes.
fn blocks(step: &StepResult) -> bool {
    match step.phase {
        Phase::Check => step.blocking && step.failed(),
        Phase::Fix => step.could_not_start(),
    }
}

/// A check that failed but was configured not to block.
fn is_advisory_failure(step: &StepResult) -> bool {
    step.phase == Phase::Check && !step.blocking && step.failed()
}

/// A check that does not block but printed something. A warn-only tool
/// exits 0 by design, so going by its exit code would drop the warnings it
/// exists to give.
fn has_advisory_output(step: &StepResult) -> bool {
    step.phase == Phase::Check && !step.blocking && !step.output.trim().is_empty()
}

/// Whether an advisory step goes on stderr: when it failed, or passed and had
/// something to say. A blocking step that passed never does — the verdict is
/// one line on success.
fn is_shown(step: &StepResult) -> bool {
    is_advisory_failure(step) || has_advisory_output(step)
}

/// Append the run to the timing log, and never let that stop a commit.
fn write_log(
    root: &Path,
    git_dir: &Path,
    config: &Config,
    files: usize,
    steps: &[StepResult],
    venv_auto_activated: bool,
    total: Duration,
) {
    let target = timelog::resolve(root, git_dir, config.log.as_deref());
    let record = RunRecord {
        ts: clock::format_rfc3339_utc(clock::now_unix()),
        repo: target.repo.clone(),
        head: git::head_short_sha(root).unwrap_or_default(),
        files,
        total_ms: millis(total),
        venv_auto_activated,
        steps: steps.iter().map(step_record).collect(),
    };

    if let Err(err) = timelog::append(&target, &record) {
        eprintln!("madoqua: could not write the timing log: {err:#}");
    }
}

fn step_record(step: &StepResult) -> StepRecord {
    StepRecord {
        name: step.name.clone(),
        phase: step.phase.as_str().to_owned(),
        ms: millis(step.duration),
        exit: step.exit,
        timed_out: step.timed_out,
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The one line a clean run prints.
///
/// The timings are in it because they are the cheapest possible nudge: a hook
/// that quietly grew to four seconds is one nobody notices until they start
/// committing less often.
fn success_line(
    mode: Mode,
    files: usize,
    total: Duration,
    steps: &[StepResult],
    venv_auto_activated: bool,
) -> String {
    let slowest = steps.iter().max_by_key(|step| step.duration).map_or_else(String::new, |step| {
        format!(", slowest: {} {}", step.name, seconds(step.duration))
    });
    let head = format!("{files} files, {}{slowest}", seconds(total));

    let note = if venv_auto_activated { " (auto-activated .venv)" } else { "" };

    let mut clauses = Vec::new();
    let applied: Vec<&str> =
        steps.iter().filter(|s| s.phase == Phase::Fix).map(|s| s.name.as_str()).collect();
    if !applied.is_empty() {
        clauses.push(format!("{} applied & staged", applied.join(", ")));
    }
    let checks: Vec<&StepResult> = steps.iter().filter(|s| s.phase == Phase::Check).collect();
    let passed: Vec<&str> = checks
        .iter()
        .filter(|s| !s.failed() && !has_advisory_output(s))
        .map(|s| s.name.as_str())
        .collect();
    let noted: Vec<&str> = checks
        .iter()
        .filter(|s| !s.failed() && has_advisory_output(s))
        .map(|s| s.name.as_str())
        .collect();
    let advised: Vec<&str> =
        checks.iter().filter(|s| is_advisory_failure(s)).map(|s| s.name.as_str()).collect();
    if checks.is_empty() {
        clauses.push("no checks run".to_owned());
    }
    if !passed.is_empty() {
        clauses.push(format!("{} passed", passed.join(", ")));
    }
    if !noted.is_empty() {
        clauses.push(format!("{} passed with output (advisory)", noted.join(", ")));
    }
    if !advised.is_empty() {
        clauses.push(format!("{} failed (advisory)", advised.join(", ")));
    }

    let label = match mode {
        Mode::Commit => "pre-commit ok",
        Mode::Full => "check ok",
    };
    format!("{label} ({head}){note}: {}", clauses.join("; "))
}

/// What goes on stderr: the failing tools, and advisory steps with something
/// to say. An advisory step says so in its header, so the reader can tell it
/// from the failure that stopped the run, and one that passed is not headed
/// as failed.
fn failure_report(failures: &[&StepResult]) -> String {
    let mut out = String::new();
    for step in failures {
        let failed = if step.failed() { " failed" } else { "" };
        let note = if step.blocking { "" } else { " (advisory)" };
        let _ = writeln!(out, "== {}{failed}{note} ==", step.name);
        out.push_str(&step.output);
        // A tool that ends without a newline would otherwise glue its last
        // line to the next tool's header.
        if !step.output.is_empty() && !step.output.ends_with('\n') {
            out.push('\n');
        }
        if step.timed_out {
            out.push_str(&slow_hint_line(step));
        }
    }
    out
}

fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::EXIT_NOT_RUN;

    fn step(name: &str, phase: Phase, ms: u64, exit: i32, output: &str) -> StepResult {
        StepResult {
            name: name.to_owned(),
            phase,
            duration: Duration::from_millis(ms),
            exit,
            timed_out: false,
            output: output.to_owned(),
            blocking: true,
            timeout: None,
            slow_hint: None,
        }
    }

    /// A step that took `ms` of a `budget_ms` timeout and passed.
    fn budgeted(name: &str, ms: u64, budget_ms: u64, hint: Option<&str>) -> StepResult {
        StepResult {
            timeout: Some(Duration::from_millis(budget_ms)),
            slow_hint: hint.map(ToOwned::to_owned),
            ..step(name, Phase::Check, ms, 0, "")
        }
    }

    #[test]
    fn a_step_past_the_threshold_of_its_timeout_is_warned_about_with_its_hint() {
        let slow = budgeted("pytest", 244_000, 300_000, Some("pytest --durations=20"));
        assert_eq!(
            budget_warnings(&[slow], 75),
            "madoqua: pytest took 244.0s of its 300s budget (81%)\n\
             madoqua: to find the slow part: pytest --durations=20\n",
            "the reader gets the size of the problem and the next command to run"
        );
    }

    #[test]
    fn a_slow_step_without_a_hint_points_at_the_key_that_would_give_one() {
        let slow = budgeted("pytest", 290_000, 300_000, None);
        let warning = budget_warnings(&[slow], 75);
        assert!(warning.starts_with("madoqua: pytest took 290.0s of its 300s budget (96%)\n"));
        assert!(warning.contains("set `slow_hint` on `pytest`"), "got: {warning}");
    }

    #[test]
    fn the_threshold_is_inclusive_and_a_step_under_it_is_not_warned_about() {
        assert!(near_budget(&budgeted("a", 75, 100, None), 75), "exactly at the threshold warns");
        assert!(!near_budget(&budgeted("a", 74, 100, None), 75), "just under it does not");
        assert!(near_budget(&budgeted("a", 51, 100, None), 50), "the threshold is configurable");
    }

    #[test]
    fn no_budget_warning_without_a_timeout_when_turned_off_or_once_timed_out() {
        let untimed = step("ty check", Phase::Check, 3_600_000, 0, "");
        assert!(!near_budget(&untimed, 75), "a step with no timeout has no budget to near");
        assert!(!near_budget(&budgeted("a", 99, 100, None), 0), "0 turns the warning off");
        let killed = StepResult { timed_out: true, exit: -1, ..budgeted("a", 100, 100, None) };
        assert!(!near_budget(&killed, 75), "a timeout is reported as a failure, not a warning");
        assert_eq!(budget_warnings(&[untimed, killed], 75), "", "and so nothing is printed");
    }

    #[test]
    fn a_slow_step_that_failed_is_still_warned_about() {
        let failed = StepResult { exit: 1, ..budgeted("pytest", 90, 100, None) };
        assert!(near_budget(&failed, 75), "it will time out next, whatever it found this time");
    }

    #[test]
    fn a_timed_out_step_ends_its_report_with_its_hint() {
        let killed = StepResult {
            timed_out: true,
            exit: -1,
            ..budgeted("pytest", 300_000, 300_000, Some("pytest --durations=20"))
        };
        let killed =
            StepResult { output: "madoqua: `pytest` was killed after 300s\n".to_owned(), ..killed };
        assert_eq!(
            failure_report(&[&killed]),
            "== pytest failed ==\nmadoqua: `pytest` was killed after 300s\n\
             madoqua: to find the slow part: pytest --durations=20\n"
        );
    }

    #[test]
    fn a_failure_that_is_not_a_timeout_gets_no_hint() {
        let failed =
            StepResult { exit: 1, ..budgeted("pytest", 1, 300_000, Some("pytest --durations=20")) };
        assert_eq!(failure_report(&[&failed]), "== pytest failed ==\n");
    }

    fn advisory(name: &str, exit: i32, output: &str) -> StepResult {
        StepResult { blocking: false, ..step(name, Phase::Check, 10, exit, output) }
    }

    fn default_steps() -> Vec<StepResult> {
        vec![
            step("ruff fix", Phase::Fix, 41, 0, ""),
            step("ruff format", Phase::Fix, 30, 0, ""),
            step("ruff check", Phase::Check, 55, 0, ""),
            step("ty check", Phase::Check, 1620, 0, ""),
        ]
    }

    #[test]
    fn a_fixer_that_complained_does_not_block_but_one_that_never_ran_does() {
        let complained = step("ruff fix", Phase::Fix, 41, 1, "");
        let missing = step("ruff format", Phase::Fix, 0, 127, "madoqua: cannot run `ruff`\n");

        assert!(
            !blocks(&complained),
            "`ruff check --fix` exits non-zero for what it could not fix; the check says so"
        );
        assert!(
            blocks(&missing),
            "no check reports a missing formatter, so the commit would record unformatted code"
        );
    }

    #[test]
    fn a_check_that_passed_does_not_block_and_one_that_failed_does() {
        assert!(!blocks(&step("ty check", Phase::Check, 1, 0, "")));
        assert!(blocks(&step("ty check", Phase::Check, 1, 1, "nope\n")));
    }

    #[test]
    fn a_failing_advisory_check_does_not_block() {
        assert!(
            !blocks(&advisory("pysentry", 1, "CVE-0000\n")),
            "advisory means reported, not fatal"
        );
        assert!(!blocks(&advisory("pysentry", EXIT_NOT_RUN, "")), "even when it never started");
    }

    #[test]
    fn a_failed_advisory_check_is_named_in_the_verdict_and_not_as_passed() {
        let steps =
            vec![step("ruff check", Phase::Check, 55, 0, ""), advisory("pysentry", 1, "x\n")];
        let line = success_line(Mode::Commit, 2, Duration::from_millis(60), &steps, false);
        assert!(
            line.ends_with("): ruff check passed; pysentry failed (advisory)"),
            "a clean verdict must not claim an advisory failure passed, got: {line}"
        );
    }

    #[test]
    fn a_passing_advisory_check_passed_like_any_other() {
        let steps = vec![advisory("pysentry", 0, "")];
        let line = success_line(Mode::Commit, 1, Duration::from_millis(10), &steps, false);
        assert!(line.ends_with("): pysentry passed"), "got: {line}");
    }

    #[test]
    fn a_passing_advisory_check_that_printed_is_named_as_having_output() {
        let steps = vec![
            step("ruff check", Phase::Check, 55, 0, ""),
            advisory("prose-lint", 0, "a.md:1:1 x\n"),
        ];
        let line = success_line(Mode::Commit, 2, Duration::from_millis(60), &steps, false);
        assert!(
            line.ends_with("): ruff check passed; prose-lint passed with output (advisory)"),
            "a reader of stdout alone has to know there is something on stderr, got: {line}"
        );
    }

    #[test]
    fn whitespace_is_not_output_worth_pointing_at() {
        let steps = vec![advisory("prose-lint", 0, "\n  \n")];
        let line = success_line(Mode::Commit, 1, Duration::from_millis(10), &steps, false);
        assert!(line.ends_with("): prose-lint passed"), "got: {line}");
        assert!(!is_shown(&steps[0]), "and nothing is printed for it");
    }

    #[test]
    fn advisory_output_is_shown_whatever_the_exit_code_but_a_blocking_pass_stays_quiet() {
        assert!(is_shown(&advisory("prose-lint", 0, "a.md:1:1 x\n")));
        assert!(is_shown(&advisory("prose-lint", 1, "a.md:1:1 x\n")));
        assert!(is_shown(&advisory("prose-lint", 1, "")), "a failure is reported even when silent");
        assert!(!is_shown(&advisory("prose-lint", 0, "")));
        assert!(
            !is_shown(&step("ruff check", Phase::Check, 1, 0, "All checks passed!\n")),
            "the verdict is one line on success: a blocking check that passed prints nothing"
        );
        assert!(!is_shown(&step("ruff fix", Phase::Fix, 1, 0, "Fixed 1 error\n")));
    }

    #[test]
    fn advisory_output_from_a_passing_check_is_headed_without_failed() {
        let advised = advisory("prose-lint", 0, "a.md:1:1 long-sentence\n");
        assert_eq!(
            failure_report(&[&advised]),
            "== prose-lint (advisory) ==\na.md:1:1 long-sentence\n",
            "a header that says failed about a check that passed would be a lie"
        );
    }

    #[test]
    fn the_full_run_says_check_ok_rather_than_pre_commit_ok() {
        let steps = vec![step("ruff check", Phase::Check, 55, 0, "")];
        let line = success_line(Mode::Full, 12, Duration::from_millis(60), &steps, false);
        assert_eq!(line, "check ok (12 files, 0.1s, slowest: ruff check 0.1s): ruff check passed");
    }

    #[test]
    fn an_advisory_failure_is_marked_as_one_in_the_report() {
        let blocking = step("ty check", Phase::Check, 1, 1, "nope\n");
        let advised = advisory("pysentry", 1, "CVE-0000\n");
        assert_eq!(
            failure_report(&[&blocking, &advised]),
            "== ty check failed ==\nnope\n== pysentry failed (advisory) ==\nCVE-0000\n",
            "the reader has to be able to tell which failure is the reason the run failed"
        );
    }

    #[test]
    fn the_verdict_is_one_line_naming_the_count_the_time_and_the_slowest_step() {
        let line =
            success_line(Mode::Commit, 3, Duration::from_millis(1834), &default_steps(), false);
        assert_eq!(
            line,
            "pre-commit ok (3 files, 1.8s, slowest: ty check 1.6s): \
             ruff fix, ruff format applied & staged; ruff check, ty check passed"
        );
        assert!(!line.contains('\n'), "a hook that prints a paragraph on success gets ignored");
    }

    #[test]
    fn an_auto_activated_venv_is_announced_in_the_verdict() {
        let line =
            success_line(Mode::Commit, 1, Duration::from_millis(100), &default_steps(), true);
        assert!(
            line.contains(") (auto-activated .venv): "),
            "the note sits between the counts and the summary, got: {line}"
        );
    }

    #[test]
    fn a_run_with_no_fixers_says_nothing_about_fixing() {
        let checks = vec![step("ruff check", Phase::Check, 55, 0, "")];
        let line = success_line(Mode::Commit, 1, Duration::from_millis(60), &checks, false);
        assert_eq!(
            line, "pre-commit ok (1 files, 0.1s, slowest: ruff check 0.1s): ruff check passed",
            "an empty fix list means no `applied & staged` clause at all"
        );
    }

    #[test]
    fn a_run_with_every_check_skipped_still_says_so() {
        let fixes = vec![step("ruff fix", Phase::Fix, 41, 0, "")];
        let line = success_line(Mode::Commit, 1, Duration::from_millis(50), &fixes, false);
        assert!(
            line.ends_with("ruff fix applied & staged; no checks run"),
            "silence about checks would read as `checks passed`, got: {line}"
        );
    }

    #[test]
    fn failures_report_only_the_tools_that_failed() {
        let failed = step("ty check", Phase::Check, 100, 1, "a.py:1: error: nope\n");
        let report = failure_report(&[&failed]);
        assert_eq!(report, "== ty check failed ==\na.py:1: error: nope\n");
        assert!(!report.contains("ruff"), "a passing tool has nothing to contribute");
    }

    #[test]
    fn output_without_a_trailing_newline_does_not_run_into_the_next_header() {
        let first = step("a", Phase::Check, 1, 1, "no newline here");
        let second = step("b", Phase::Check, 1, 1, "");
        assert_eq!(
            failure_report(&[&first, &second]),
            "== a failed ==\nno newline here\n== b failed ==\n"
        );
    }
}
