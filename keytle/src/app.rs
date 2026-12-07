//! The TUI state machine: what the app knows and what a key means to it.
//!
//! Everything here is terminal-free. [`App::handle_key`] takes a key event and a
//! timestamp and returns an [`Action`], so the whole interaction can be driven
//! from a test without a TTY, and the event loop in `main` stays a thin adapter
//! that turns `Action`s into drawing and quitting.
//!
//! The key map is deliberately small: `esc` abandons a lesson without recording
//! it, `tab` restarts, `q` quits only from the idle typing screen (while a lesson
//! runs, `q` is a letter to type), and `ctrl-c` always quits. Every other
//! character is fed to the session - after positional translation when emulation
//! is on, because the terminal reports the *host* layout's character.
//!
//! Nothing in the key map unlocks a letter: progression is the engine's alone,
//! decided from the evidence of finished lessons (see [`App::finish_lesson`]).
//! A typist cannot skip ahead by pressing a key, and cannot pin a set either - a
//! profile that disagrees with the lessons is impossible to produce by hand.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use keytle_core::config::{adjusted_notice, Config, ConfigError, Mode, AUTO_NEXT_MS};
use keytle_core::corpora;
use keytle_core::corpus::{Corpus, CorpusError};
use keytle_core::emulate::Emulator;
use keytle_core::engine::generate::{generate, Lesson, Note};
use keytle_core::engine::profile::{Profile, ProfileError, Verdict};
use keytle_core::layout::{Layout, LayoutError};
use keytle_core::layouts;
use keytle_core::paths::Paths;
use keytle_core::stats::{self, Filter, KeyRow, TestRecord};
use keytle_core::typing::{SessionStats, TypingSession};

/// Which screen is in front.
///
/// `Typing` is home: `s` opens the dashboard from it, `?` the help, and `esc`
/// or `q` closes both again - always back to typing, because that is the screen
/// a lesson starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Typing,
    Stats,
    Settings,
    Help,
    Results,
}

/// What the event loop should do after a key has been handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Nothing beyond the usual redraw.
    Redraw,
    /// Leave the alternate screen and exit.
    Quit,
    /// A lesson was started (or restarted): redraw from the top.
    StartLesson,
    /// The lesson's last character has been typed; the loop should record it.
    Finish,
}

/// Why the app could not start.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("layout \"{id}\": {source}")]
    Layout { id: String, source: LayoutError },
    #[error("corpus \"{lang}\": {source}")]
    Corpus { lang: String, source: CorpusError },
}

/// Which series the dashboard's chart draws. `c` cycles speed → accuracy →
/// both, and the toggle is remembered for the session, not written anywhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChartMode {
    /// Net words per minute, one column per test.
    #[default]
    Speed,
    /// Per-test accuracy, on a fixed 0–100% scale.
    Accuracy,
    /// Both, speed on top.
    Both,
}

impl ChartMode {
    /// The next mode in the cycle, wrapping back to speed.
    pub fn next(self) -> ChartMode {
        match self {
            ChartMode::Speed => ChartMode::Accuracy,
            ChartMode::Accuracy => ChartMode::Both,
            ChartMode::Both => ChartMode::Speed,
        }
    }

    /// The one word the chart's title uses.
    pub fn label(self) -> &'static str {
        match self {
            ChartMode::Speed => "speed",
            ChartMode::Accuracy => "accuracy",
            ChartMode::Both => "speed + accuracy",
        }
    }
}

/// What the stats dashboard is showing. `None` means "every one in the file".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsFilter {
    pub layout: Option<String>,
    pub lang: Option<String>,
    /// Fold pseudo/words/sentences into one line; the header says `(merged)`.
    pub merged: bool,
    /// Which series the chart plots; `c` cycles it.
    pub chart: ChartMode,
}

impl StatsFilter {
    /// The store filter this selection means. Merging modes is exactly "no mode
    /// predicate", so the view never folds anything itself.
    pub fn to_filter(&self, mode: Mode) -> Filter {
        Filter {
            layout: self.layout.clone(),
            lang: self.lang.clone(),
            mode: (!self.merged).then_some(mode),
        }
    }
}

/// The few numbers the idle (home) screen shows: enough to see where the drill
/// stands without opening the dashboard, for the *configured* pair and mode.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HomeSummary {
    pub tests: usize,
    pub latest_wpm: f32,
    pub best_wpm: Option<f32>,
    pub consistency: f32,
    /// The weakest keys of the recent window, weakest first (at most three).
    pub weakest: Vec<KeyRow>,
}

/// What the unlock rule said, with the letter it was talking about, so a screen
/// can explain a block instead of only naming the verdict.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnlockOutcome {
    /// The next letter of the teaching order, if any is left.
    pub next: Option<char>,
    pub verdict: Verdict,
    /// Mean confidence of the reachable unlocked keys, at the same instant.
    pub mean: Option<f32>,
}

/// The settings screen's editable rows, in the order they are drawn. The index
/// into this table is the cursor the screen moves, and each row's values come
/// from [`App::settings_values`].
pub const SETTINGS_ROWS: [&str; 9] = [
    "layout",
    "host layout",
    "language",
    "mode",
    "emulate",
    "strict",
    "lesson words",
    "target wpm",
    "auto next",
];

/// How long a notice line stays on screen before the hints come back.
const NOTICE_MS: u64 = 3_000;

/// How many recent tests the home panel's weakest-key list looks at.
const HOME_KEY_WINDOW: usize = 20;

/// The lesson sizes `settings_cycle` steps through, smallest first.
const LESSON_WORDS: [usize; 5] = [10, 20, 30, 40, 50];
/// The target speeds `settings_cycle` steps through, slowest first.
const TARGET_WPMS: [f32; 7] = [40.0, 60.0, 80.0, 100.0, 120.0, 150.0, 200.0];

/// Everything the UI reads: settings, the two boards, the profile, the lesson.
pub struct App {
    pub config: Config,
    /// The layout being taught.
    pub layout: Layout,
    /// Host board mapped positionally onto the target board. It keeps the host
    /// layout too; `emulator.host()` is the way to read it.
    pub emulator: Emulator,
    pub profile: Profile,
    pub corpus: Corpus,
    pub session: Option<TypingSession>,
    pub lesson: Option<Lesson>,
    pub screen: Screen,
    /// One line under the keyboard: an abort, a note, a save failure.
    pub notice: Option<String>,
    /// The notice [`App::tick`] last saw. Used to stamp the moment a line
    /// appeared, so every notice expires after [`NOTICE_MS`] without each
    /// assignment having to carry a clock reading.
    notice_seen: Option<String>,
    /// When `notice_seen` should go away; `None` while there is nothing to show.
    notice_expires_ms: Option<u64>,
    pub lesson_started_ms: u64,
    /// The last finished lesson's totals, for the results screen.
    pub last_stats: Option<SessionStats>,
    /// The character that was just mistyped, for error styling. Cleared by the
    /// next hit.
    pub last_miss: Option<char>,
    /// The lesson history, in file order. Loaded at start-up, appended on finish.
    pub records: Vec<TestRecord>,
    /// Why the history could not be read, when it could not. Kept so the screens
    /// that show history can say so instead of quietly showing none.
    history_error: Option<String>,
    /// The three weakest keys of the last finished lesson, weakest first.
    pub last_weak: Vec<KeyRow>,
    /// The unlock rule's answer after the last finished lesson.
    pub last_unlock: Option<UnlockOutcome>,
    /// When the results screen appeared, so it can start the next lesson on its
    /// own once it has been left alone for [`AUTO_NEXT_MS`].
    results_shown_ms: Option<u64>,
    /// The last clock reading the app was given, so a countdown can be drawn
    /// without the view reaching for a clock of its own.
    clock_ms: u64,
    /// What the stats dashboard is currently filtered to.
    pub stats: StatsFilter,
    /// Target characters the host board can actually produce: the practice
    /// alphabet, and the set the board dims keys from.
    reachable_chars: BTreeSet<char>,
    profile_path: PathBuf,
    tests_path: PathBuf,
    /// Where layouts, profiles and the history live. A layout or language
    /// switch has to resolve the new layout and the new profile file from here.
    paths: Paths,
    /// The host board's layout, kept so reachability can be recomputed when the
    /// settings change the host or turn emulation on and off.
    host: Layout,
    /// Which row the settings cursor is on, as an index into [`SETTINGS_ROWS`].
    settings_row: usize,
    /// What a clamped load had to change, shown once on the settings screen and
    /// then forgotten, so it is a report rather than a permanent banner.
    settings_adjusted: Option<String>,
    /// The screen `?` was pressed on, so help closes back onto it.
    help_return: Screen,
}

impl App {
    /// Load the layout, the host board, the profile and the corpus.
    ///
    /// A profile that cannot be read is not an error on first run: a fresh one is
    /// created, and saved best-effort so the next start finds it. Layout and
    /// corpus failures are real errors - without them there is no lesson.
    pub fn new(config: Config, paths: &Paths, now_ms: u64) -> Result<App, AppError> {
        // Whatever the caller read off disk, what the app runs on is in range:
        // a zero speed or an empty lesson would break the drill downstream.
        let mut config = config;
        let adjusted = config.clamp();
        let layout_dir = paths.layouts_dir();
        let layout =
            layouts::load(&config.layout, &layout_dir).map_err(|source| AppError::Layout {
                id: config.layout.clone(),
                source,
            })?;
        let host =
            layouts::load(&config.host_layout, &layout_dir).map_err(|source| AppError::Layout {
                id: config.host_layout.clone(),
                source,
            })?;
        let corpus =
            corpora::load(&config.language, Some(&paths.corpora_dir())).map_err(|source| {
                AppError::Corpus {
                    lang: config.language.clone(),
                    source,
                }
            })?;
        let emulator = Emulator::new(host.clone(), layout.clone());
        let profile_path = paths.profile_file(&config.layout, &config.language);
        // A fresh profile stands in until `load_profile` below reads the file;
        // on first run it is the one that gets saved.
        let profile = Profile::new(&layout, &config.language, now_ms);
        let reachable_chars = chars_reachable(&layout, &emulator, config.emulate);
        let tests_path = paths.tests_file();
        // An unreadable or corrupted history must not stop the trainer from
        // starting: the error is kept and the history screens say so, while the
        // typing works and every new test is still appended.
        let (records, history_error) = match stats::read_all(&tests_path) {
            Ok(records) => (records, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
        let stats_filter = StatsFilter {
            layout: Some(config.layout.clone()),
            lang: Some(config.language.clone()),
            merged: false,
            chart: ChartMode::Speed,
        };
        let mut app = App {
            config,
            layout,
            host,
            emulator,
            profile,
            corpus,
            session: None,
            lesson: None,
            screen: Screen::Typing,
            notice: None,
            notice_seen: None,
            notice_expires_ms: None,
            lesson_started_ms: now_ms,
            last_stats: None,
            last_miss: None,
            reachable_chars,
            profile_path,
            tests_path,
            records,
            history_error,
            last_weak: Vec::new(),
            last_unlock: None,
            results_shown_ms: None,
            clock_ms: now_ms,
            stats: stats_filter,
            paths: paths.clone(),
            settings_row: 0,
            settings_adjusted: adjusted_notice(&adjusted),
            help_return: Screen::Typing,
        };
        // The file's progress wins over the placeholder whenever there is one.
        app.load_profile(now_ms);
        Ok(app)
    }

    /// Handle one key. Pure: no terminal is touched, and the clock comes in.
    pub fn handle_key(&mut self, key: KeyEvent, now_ms: u64) -> Action {
        self.clock_ms = now_ms;
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            return Action::Quit;
        }
        // Activity on the results screen holds the automatic next lesson back:
        // the typist is reading, or about to press one of its own keys.
        if self.screen == Screen::Results {
            self.results_shown_ms = Some(now_ms);
        }
        // Settings and help own their keys outright: a stale `enter` must not
        // start a lesson behind a panel.
        match self.screen {
            Screen::Settings => return self.settings_key(key, now_ms),
            Screen::Help => return self.help_key(key),
            _ => {}
        }
        if self.screen != Screen::Typing {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.screen = Screen::Typing;
                    self.notice = None;
                }
                // `tab` is the dashboard's way back to the keyboard; on results
                // it is the same as enter, because there is nothing to filter.
                KeyCode::Tab if self.screen == Screen::Stats => self.screen = Screen::Typing,
                KeyCode::Enter | KeyCode::Tab => {
                    self.start_lesson(now_ms);
                    return Action::StartLesson;
                }
                // `space` is the second way into a lesson here, and like `enter`
                // it is a way in rather than a keystroke: starting the drill must
                // not charge the space to the first letter as a miss.
                KeyCode::Char(' ') if self.screen == Screen::Results => {
                    self.start_lesson(now_ms);
                    return Action::StartLesson;
                }
                // On the results screen a letter is the next lesson's first
                // keystroke: the drill continues without a trip through a menu,
                // and `s`/`?` keep their own meanings below.
                KeyCode::Char(c) if self.screen == Screen::Results && c != 's' && c != '?' => {
                    self.start_lesson(now_ms);
                    return self.type_char(c, now_ms);
                }
                _ => self.other_screen_char(key.code),
            }
            return Action::Redraw;
        }
        match key.code {
            KeyCode::Esc => {
                if self.session.take().is_some() {
                    // Abandoned lessons are not recorded: no profile totals, no
                    // stats line. The screen stays idle and ready.
                    self.lesson = None;
                    self.last_miss = None;
                    self.notice = Some("lesson abandoned - nothing recorded".to_string());
                }
                Action::Redraw
            }
            KeyCode::Tab => {
                self.start_lesson(now_ms);
                Action::StartLesson
            }
            KeyCode::Char('q') if self.is_idle() => Action::Quit,
            KeyCode::Char('s') if self.is_idle() => {
                self.open_stats();
                Action::Redraw
            }
            KeyCode::Char('?') if self.is_idle() => {
                self.open_help();
                Action::Redraw
            }
            KeyCode::Char(',') if self.is_idle() => {
                self.open_settings();
                Action::Redraw
            }
            // The ways into a lesson come before the catch-all character arm:
            // `space` is a second `enter`, and reaching `type_char` with it would
            // start the lesson *and* charge the space to the first letter as a
            // miss. Anything else is a keystroke for the lesson that is running.
            KeyCode::Enter | KeyCode::Char(' ') if self.is_idle() => {
                self.start_lesson(now_ms);
                Action::StartLesson
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.type_char(c, now_ms)
            }
            _ => {
                if let Some(session) = &mut self.session {
                    session.ignore_input();
                }
                Action::Redraw
            }
        }
    }

    /// Score one character: translate it when emulating, then feed the session.
    fn type_char(&mut self, typed: char, now_ms: u64) -> Action {
        if self.session.is_none() {
            self.start_lesson(now_ms);
            if self.session.is_none() {
                return Action::Redraw;
            }
        }
        let typed = if self.config.emulate {
            match self.emulator.translate(typed) {
                Some(mapped) => mapped,
                None => {
                    // The host has no key at that level: not a typo, just not a
                    // keystroke the trainer can charge. Say so, so the learner
                    // knows the stroke was ignored rather than mis-typed.
                    if let Some(session) = &mut self.session {
                        session.ignore_input();
                    }
                    self.notice = Some(format!(
                        "{typed} ignored - the target layout has no key at that level"
                    ));
                    return Action::Redraw;
                }
            }
        } else {
            typed
        };
        let Some(session) = &mut self.session else {
            return Action::Redraw;
        };
        let outcome = session.apply(typed, now_ms);
        self.last_miss = match outcome {
            keytle_core::typing::Outcome::Miss { typed, .. } => Some(typed),
            keytle_core::typing::Outcome::Hit => None,
            _ => self.last_miss,
        };
        if session.is_complete() {
            Action::Finish
        } else {
            Action::Redraw
        }
    }

    /// Generate a lesson for the profile's current alphabet and start typing it.
    pub fn start_lesson(&mut self, now_ms: u64) {
        let mut rng = rand::rng();
        let lesson = generate(
            &self.layout,
            &self.corpus,
            &self.config.language,
            &self.profile.keys,
            &self.profile.unlocked,
            &self.reachable_chars,
            self.config.mode,
            self.config.lesson_words,
            &mut rng,
        );
        self.last_miss = None;
        self.lesson_started_ms = now_ms;
        self.results_shown_ms = None;
        self.screen = Screen::Typing;
        if lesson.text.is_empty() {
            self.session = None;
            self.lesson = None;
            self.notice = Some("no typable text for these keys - check the layout".to_string());
            return;
        }
        self.notice = lesson.note.map(note_text);
        self.session = Some(TypingSession::new(&lesson.text, self.config.strict, now_ms));
        self.lesson = Some(lesson);
    }

    /// Record a completed lesson: append one line to the stats file, fold the
    /// totals into the profile, act on the unlock rule, and show the results.
    ///
    /// A session that is not complete is left alone. The append happens before
    /// the profile save so a crash between the two costs an unlock, not a test:
    /// the stats file is the history, and losing a finished lesson is worse.
    pub fn finish_lesson(&mut self, now_ms: u64) {
        let Some(session) = &self.session else {
            return;
        };
        if !session.is_complete() {
            return;
        }
        let stats = session.stats();
        let unlocked_before = u32::try_from(self.profile.unlocked.len()).unwrap_or(u32::MAX);
        // The evidence from this lesson is what the rule should judge, so the
        // fold comes before the verdict.
        self.profile.absorb(&stats);
        self.profile.tick_session(now_ms);
        let outcome = self.unlock_outcome();
        let events = self.profile.apply(
            outcome.verdict,
            &self.layout,
            &self.config.language,
            &self.reachable_chars,
            now_ms,
        );
        let unlocked_after = u32::try_from(self.profile.unlocked.len()).unwrap_or(u32::MAX);
        let record = TestRecord {
            v: keytle_core::stats::RECORD_VERSION,
            ts: rfc3339(now_ms),
            layout: self.config.layout.clone(),
            host: self.config.host_layout.clone(),
            emulated: self.config.emulate,
            lang: self.config.language.clone(),
            mode: self.config.mode,
            lesson: self.profile.lesson_index,
            wpm: stats.net_wpm,
            raw_wpm: stats.raw_wpm,
            accuracy: stats.accuracy,
            duration_ms: stats.duration_ms,
            keys: stats.per_key.clone(),
            unlocked_before,
            unlocked_after,
        };
        let mut notice = format!(
            "lesson done - {:.0} wpm, {:.0}% accuracy",
            stats.net_wpm,
            stats.accuracy * 100.0
        );
        if !events.is_empty() {
            let keys: Vec<String> = events.iter().map(|event| event.ch.to_string()).collect();
            notice.push_str(&format!(" · unlocked {}", keys.join(", ")));
        }
        match stats::append(&self.tests_path, &record) {
            Ok(()) => self.records.push(record),
            Err(err) => notice.push_str(&format!(" (test not recorded: {err})")),
        }
        self.profile.lesson_index = self.profile.lesson_index.saturating_add(1);
        if let Err(err) = self.profile.save(&self.profile_path) {
            notice.push_str(&format!(" (profile not saved: {err})"));
        }
        let weak = self.weakest_keys();
        self.last_weak = weak;
        // A successful lesson already names its letters in the notice; the
        // verdict line is for a typist still short of the gate, so it is
        // cleared rather than left describing an unlock that has just happened.
        self.last_unlock = events.is_empty().then_some(outcome);
        self.notice = Some(notice);
        self.last_stats = Some(stats);
        self.session = None;
        self.screen = Screen::Results;
        self.results_shown_ms = Some(now_ms);
    }

    /// Switch the layout being taught, and load the profile that belongs to the
    /// new (layout, language) pair.
    ///
    /// Nothing carries over: the profile file *is* a pair's whole memory, so
    /// switching to `bepo` reads `bepo.<lang>.json` and can never show the
    /// unlocks earned on the board that was on screen a moment ago.
    pub fn switch_layout(&mut self, id: &str, now_ms: u64) -> Result<(), AppError> {
        let previous = std::mem::replace(&mut self.config.layout, id.to_string());
        if let Err(err) = self.rebuild(now_ms) {
            self.config.layout = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Switch the corpus language, loading the profile for the new pair.
    pub fn switch_language(&mut self, lang: &str, now_ms: u64) -> Result<(), AppError> {
        let previous = std::mem::replace(&mut self.config.language, lang.to_string());
        if let Err(err) = self.rebuild(now_ms) {
            self.config.language = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Re-derive everything that depends on the config: both boards, the
    /// emulator, the reachable alphabet, the corpus and the profile.
    ///
    /// Every load happens before any assignment, so a layout or corpus that does
    /// not resolve leaves the app exactly as it was.
    fn rebuild(&mut self, now_ms: u64) -> Result<(), AppError> {
        let dir = self.paths.layouts_dir();
        let layout =
            layouts::load(&self.config.layout, &dir).map_err(|source| AppError::Layout {
                id: self.config.layout.clone(),
                source,
            })?;
        let host =
            layouts::load(&self.config.host_layout, &dir).map_err(|source| AppError::Layout {
                id: self.config.host_layout.clone(),
                source,
            })?;
        let corpus = corpora::load(&self.config.language, Some(&self.paths.corpora_dir()))
            .map_err(|source| AppError::Corpus {
                lang: self.config.language.clone(),
                source,
            })?;
        self.emulator = Emulator::new(host.clone(), layout.clone());
        self.layout = layout;
        self.host = host;
        self.corpus = corpus;
        self.refresh_reachability();
        self.load_profile(now_ms);
        // A lesson in flight was generated for the old alphabet.
        self.session = None;
        self.lesson = None;
        self.last_miss = None;
        Ok(())
    }

    /// Called by the event loop when no key has arrived: a results screen that
    /// has been left alone long enough starts the next lesson by itself.
    ///
    /// Nothing happens while a lesson runs, on any other screen, or when
    /// `auto_next` is off - those states have their own ways forward.
    pub fn tick(&mut self, now_ms: u64) -> Action {
        self.clock_ms = now_ms;
        self.expire_notice(now_ms);
        if self.screen != Screen::Results || !self.config.auto_next {
            return Action::Redraw;
        }
        let Some(shown) = self.results_shown_ms else {
            return Action::Redraw;
        };
        if now_ms.saturating_sub(shown) < AUTO_NEXT_MS {
            return Action::Redraw;
        }
        self.start_lesson(now_ms);
        Action::StartLesson
    }

    /// How long the results screen still waits before starting the next lesson,
    /// or `None` when it will not start one by itself.
    /// Let a line live long enough to be read, then take it away: a notice that
    /// stays forever hides the key hints underneath it. The clock starts the
    /// first time a tick *sees* a notice, so a line set by a keypress, a save or
    /// a lesson starts its three seconds as soon as the event loop runs again.
    fn expire_notice(&mut self, now_ms: u64) {
        if self.notice != self.notice_seen {
            self.notice_seen.clone_from(&self.notice);
            self.notice_expires_ms = self.notice.as_ref().map(|_| now_ms + NOTICE_MS);
            return;
        }
        let Some(expires) = self.notice_expires_ms else {
            return;
        };
        if now_ms >= expires {
            self.notice = None;
            self.notice_seen = None;
            self.notice_expires_ms = None;
        }
    }

    pub fn auto_next_in_ms(&self) -> Option<u64> {
        if !self.config.auto_next {
            return None;
        }
        let shown = self.results_shown_ms?;
        Some(AUTO_NEXT_MS.saturating_sub(self.clock_ms.saturating_sub(shown)))
    }

    /// Which characters the host board can actually type, at the level each
    /// one sits at. This is the practice alphabet and what the board may draw
    /// as typable, so a key the host cannot produce never looks available.
    fn refresh_reachability(&mut self) {
        self.reachable_chars = chars_reachable(&self.layout, &self.emulator, self.config.emulate);
    }

    /// Load the profile for the current (layout, language) pair, creating and
    /// saving a fresh one when there is no file yet.
    fn load_profile(&mut self, now_ms: u64) {
        let path = self
            .paths
            .profile_file(&self.config.layout, &self.config.language);
        self.profile = match Profile::load(&path) {
            Ok(profile) => profile,
            Err(err) => {
                // A missing file is simply a first run: there is nothing to lose
                // and nothing to say. An unreadable or corrupt one is not - it
                // held the learner's progress, and the fresh profile saved below
                // overwrites it, so a copy is kept and the loss is said out loud
                // instead of being swallowed.
                let first_run = matches!(
                    &err,
                    ProfileError::Read { source, .. }
                        if source.kind() == io::ErrorKind::NotFound
                );
                let backup = (!first_run && path.exists()).then(|| backup_corrupt(&path));
                let profile = Profile::new(&self.layout, &self.config.language, now_ms);
                let saved = profile.save(&path);
                self.notice = match (first_run, backup, saved) {
                    (true, _, Ok(())) => None,
                    (true, _, Err(save_err)) => {
                        Some(format!("profile not saved: {save_err}"))
                    }
                    (false, Some(Ok(copy)), _) => Some(format!(
                        "profile could not be read ({err}) - kept a copy at {} and started fresh",
                        copy.display()
                    )),
                    (false, Some(Err(copy_err)), _) => Some(format!(
                        "profile could not be read ({err}) - could not back it up ({copy_err}) - started fresh"
                    )),
                    (false, None, Ok(())) => Some(err.to_string()),
                    (false, None, Err(save_err)) => Some(format!("{err} · not saved: {save_err}")),
                };
                profile
            }
        };
        self.profile_path = path;
    }

    /// Change one config field and rebuild; a value that does not resolve is
    /// rolled back rather than left half-applied.
    fn edit_config(&mut self, now_ms: u64, change: impl FnOnce(&mut Config)) {
        let previous = self.config.clone();
        change(&mut self.config);
        if let Err(err) = self.rebuild(now_ms) {
            self.config = previous;
            self.notice = Some(err.to_string());
        }
    }

    /// Note that a load had to clamp values, so the settings screen can say so.
    /// Shown once: [`App::open_settings`] takes it.
    pub fn note_adjustments(&mut self, adjusted: &[String]) {
        if let Some(notice) = adjusted_notice(adjusted) {
            self.settings_adjusted = Some(notice);
        }
    }

    /// Open the settings screen, remembering the settings `esc` puts back.
    ///
    /// A clamped load is reported here, once: the settings screen is exactly
    /// where the file and the trainer disagreeing matters.
    pub fn open_settings(&mut self) {
        self.settings_row = 0;
        self.screen = Screen::Settings;
        self.notice = self.settings_adjusted.take();
    }

    /// Leave the settings screen. Every edit took effect the moment it was
    /// made, so leaving writes them out rather than cancelling them: there is
    /// no half-applied state for a stray `esc` to fall back into.
    pub fn leave_settings(&mut self, now_ms: u64) {
        self.screen = Screen::Typing;
        if let Err(err) = self.save_settings(now_ms) {
            self.notice = Some(format!("settings not saved: {err}"));
        }
    }

    /// Write the edited settings to the config file, then read them back from
    /// it - so what the screen shows is exactly what a restart would load.
    pub fn save_settings(&mut self, now_ms: u64) -> Result<PathBuf, ConfigError> {
        let path = self.paths.config_file();
        self.config.save(&path)?;
        let (config, adjusted) = Config::load_reporting(&path)?;
        self.config = config;
        // A value the file could not keep in range is said, not silently fixed.
        let clamped = adjusted_notice(&adjusted).map(|notice| format!(" · {notice}"));
        match self.rebuild(now_ms) {
            Ok(()) => {
                self.notice = Some(format!(
                    "settings saved to {}{}",
                    path.display(),
                    clamped.unwrap_or_default()
                ))
            }
            // The file is good; only the live reload failed. Say which.
            Err(err) => self.notice = Some(format!("saved to {}, but: {err}", path.display())),
        }
        Ok(path)
    }

    /// Where a saved config would go, as the settings screen states it.
    pub fn config_file(&self) -> PathBuf {
        self.paths.config_file()
    }

    /// Which row the settings cursor is on.
    pub fn settings_row(&self) -> usize {
        self.settings_row
    }

    /// The value of every settings row, in [`SETTINGS_ROWS`] order.
    pub fn settings_values(&self) -> Vec<String> {
        vec![
            self.config.layout.clone(),
            self.config.host_layout.clone(),
            self.config.language.clone(),
            self.config.mode.to_string(),
            on_off(self.config.emulate),
            on_off(self.config.strict),
            self.config.lesson_words.to_string(),
            format!("{:.0}", self.config.target_wpm),
            on_off(self.config.auto_next),
        ]
    }

    /// Move the settings cursor by `delta` rows, wrapping at either end.
    pub fn settings_move(&mut self, delta: isize) {
        let rows = SETTINGS_ROWS.len() as isize;
        self.settings_row = ((self.settings_row as isize + delta).rem_euclid(rows)) as usize;
    }

    /// Step the selected setting to its next (or previous) value and apply it to
    /// the live app, so the typing screen matches what the settings show.
    pub fn settings_cycle(&mut self, now_ms: u64, forward: bool) {
        match self.settings_row {
            0 => {
                let ids = layouts::available(&self.paths.layouts_dir());
                let next = step_in(&ids, &self.config.layout, forward);
                if let Err(err) = self.switch_layout(&next, now_ms) {
                    self.notice = Some(err.to_string());
                }
            }
            1 => {
                let ids: Vec<String> = layouts::host_ids()
                    .iter()
                    .map(|id| (*id).to_string())
                    .collect();
                let next = step_in(&ids, &self.config.host_layout, forward);
                self.edit_config(now_ms, |config| config.host_layout = next);
            }
            2 => {
                let langs: Vec<String> = corpora::languages()
                    .iter()
                    .map(|l| (*l).to_string())
                    .collect();
                let next = step_in(&langs, &self.config.language, forward);
                if let Err(err) = self.switch_language(&next, now_ms) {
                    self.notice = Some(err.to_string());
                }
            }
            3 => {
                const MODES: [Mode; 3] = [Mode::Pseudo, Mode::Words, Mode::Sentences];
                let at = MODES
                    .iter()
                    .position(|mode| *mode == self.config.mode)
                    .unwrap_or(0);
                let next = if forward {
                    (at + 1) % MODES.len()
                } else {
                    (at + 2) % MODES.len()
                };
                self.config.mode = MODES[next];
            }
            4 => {
                self.config.emulate = !self.config.emulate;
                // Emulation is what makes a position out of reach in the first
                // place, so the alphabet depends on this flag.
                self.refresh_reachability();
            }
            5 => self.config.strict = !self.config.strict,
            6 => {
                self.config.lesson_words =
                    step_in(&LESSON_WORDS, &self.config.lesson_words, forward);
            }
            7 => {
                self.config.target_wpm = step_in(&TARGET_WPMS, &self.config.target_wpm, forward);
            }
            _ => self.config.auto_next = !self.config.auto_next,
        }
    }

    /// Open the help screen, remembering where to return to.
    pub fn open_help(&mut self) {
        self.help_return = self.screen;
        self.screen = Screen::Help;
        self.notice = None;
    }

    /// Close help, back where it was opened from.
    pub fn close_help(&mut self) {
        self.screen = self.help_return;
    }

    /// Show the dashboard, re-reading the history first so a lesson finished in
    /// another window (or by another tool) is not invisible.
    pub fn open_stats(&mut self) {
        match stats::read_all(&self.tests_path) {
            Ok(records) => {
                self.records = records;
                self.history_error = None;
            }
            Err(err) => {
                self.records = Vec::new();
                self.history_error = Some(err.to_string());
            }
        }
        self.screen = Screen::Stats;
    }

    /// The history-read failure, phrased for every screen that draws it, or
    /// `None` when the file read cleanly.
    pub fn history_error(&self) -> Option<String> {
        self.history_error
            .as_ref()
            .map(|err| format!("history could not be read: {err} - new tests are still recorded"))
    }

    /// What the unlock rule would say right now, with the letter it is about.
    pub fn unlock_outcome(&self) -> UnlockOutcome {
        let target = self.config.target_interval_ms();
        UnlockOutcome {
            next: self
                .profile
                .next_key(&self.layout, &self.config.language, &self.reachable_chars),
            verdict: self.profile.verdict(
                &self.layout,
                &self.config.language,
                &self.reachable_chars,
                target,
            ),
            mean: self.profile.mean_confidence(&self.reachable_chars, target),
        }
    }

    /// The numbers the idle screen shows, for the configured pair and mode.
    ///
    /// The dashboard's own filter is deliberately not used: the home panel is
    /// about the drill the next keypress will start, not about whichever layout
    /// the dashboard was last switched to.
    pub fn home_summary(&self) -> HomeSummary {
        let filter = Filter {
            layout: Some(self.config.layout.clone()),
            lang: Some(self.config.language.clone()),
            mode: Some(self.config.mode),
        };
        // Tests and the latest speed come from the whole history; only the
        // numbers that would be skewed by a five-second warm-up (best,
        // consistency) honour the charting floor.
        let matching: Vec<&keytle_core::stats::TestRecord> = self
            .records
            .iter()
            .filter(|rec| filter.matches(rec))
            .collect();
        let speed: Vec<f32> = stats::series(&self.records, &filter)
            .iter()
            .map(|point| point.wpm)
            .collect();
        HomeSummary {
            tests: matching.len(),
            latest_wpm: matching.last().map_or(0.0, |rec| rec.wpm),
            best_wpm: stats::personal_best(&self.records, &filter),
            consistency: stats::consistency(&speed),
            weakest: stats::key_rows(
                &self.records,
                &filter,
                HOME_KEY_WINDOW,
                self.config.target_interval_ms(),
            )
            .into_iter()
            .take(3)
            .collect(),
        }
    }

    /// The three weakest keys of the last recorded lesson, weakest first.
    fn weakest_keys(&self) -> Vec<KeyRow> {
        let filter = Filter {
            layout: Some(self.config.layout.clone()),
            lang: Some(self.config.language.clone()),
            mode: Some(self.config.mode),
        };
        // A window of one: this lesson is what the results screen is about.
        stats::key_rows(&self.records, &filter, 1, self.config.target_interval_ms())
            .into_iter()
            .take(3)
            .collect()
    }

    /// Every choice `s` cycles: the configured layout, then the others the file
    /// mentions, then "all layouts".
    pub fn layout_choices(&self) -> Vec<Option<String>> {
        let mut choices = vec![Some(self.config.layout.clone())];
        choices.extend(
            self.seen("layout")
                .filter(|id| *id != self.config.layout)
                .map(Some),
        );
        choices.push(None);
        choices
    }

    /// Every choice `l` cycles, the same way as [`App::layout_choices`].
    pub fn lang_choices(&self) -> Vec<Option<String>> {
        let mut choices = vec![Some(self.config.language.clone())];
        choices.extend(
            self.seen("lang")
                .filter(|id| *id != self.config.language)
                .map(Some),
        );
        choices.push(None);
        choices
    }

    /// The distinct layouts or languages the history mentions, in file order.
    fn seen(&self, field: &str) -> impl Iterator<Item = String> + '_ {
        let mut seen: Vec<String> = Vec::new();
        for rec in &self.records {
            let value = if field == "layout" {
                &rec.layout
            } else {
                &rec.lang
            };
            if !value.is_empty() && !seen.contains(value) {
                seen.push(value.clone());
            }
        }
        seen.into_iter()
    }

    /// Keys the settings screen owns: `w` saves, `esc`/`q` throw the edits away,
    /// `j`/`k` (or the up/down arrows) move the cursor, and `space`, `enter`,
    /// `l` or the right arrow step the selected value forward while `h` or the
    /// left arrow step it back.
    fn settings_key(&mut self, key: KeyEvent, now_ms: u64) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.leave_settings(now_ms),
            KeyCode::Char('w') => {
                if let Err(err) = self.save_settings(now_ms) {
                    self.notice = Some(format!("not saved: {err}"));
                }
            }
            KeyCode::Char('j') | KeyCode::Down => self.settings_move(1),
            KeyCode::Char('k') | KeyCode::Up => self.settings_move(-1),
            KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                self.settings_cycle(now_ms, true)
            }
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => {
                self.settings_cycle(now_ms, false)
            }
            _ => {}
        }
        Action::Redraw
    }

    /// Keys the help screen owns: any of the ways out closes it.
    fn help_key(&mut self, key: KeyEvent) -> Action {
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Tab | KeyCode::Enter
        ) {
            self.close_help();
        }
        Action::Redraw
    }

    /// Handle the letters the non-typing screens own.
    fn other_screen_char(&mut self, code: KeyCode) {
        match (self.screen, code) {
            (Screen::Results, KeyCode::Char('s')) => self.open_stats(),
            (Screen::Results | Screen::Stats, KeyCode::Char('?')) => self.open_help(),
            (Screen::Stats, KeyCode::Char('c')) => self.stats.chart = self.stats.chart.next(),
            (Screen::Stats, KeyCode::Char('s')) => self.cycle_layout(true),
            (Screen::Stats, KeyCode::Char('S')) => self.cycle_layout(false),
            (Screen::Stats, KeyCode::Char('l')) => self.cycle_lang(),
            (Screen::Stats, KeyCode::Char('m')) => self.stats.merged = !self.stats.merged,
            (Screen::Stats, KeyCode::Char('a')) => self.stats.layout = None,
            _ => {}
        }
    }

    /// Step the layout choice forward (`s`) or back (`S`).
    fn cycle_layout(&mut self, forward: bool) {
        let list = self.layout_choices();
        self.stats.layout = step(&list, &self.stats.layout, forward);
    }

    /// Step the language choice, in the same order.
    fn cycle_lang(&mut self) {
        let list = self.lang_choices();
        self.stats.lang = step(&list, &self.stats.lang, true);
    }

    /// Bracketed paste and other non-keystroke input: seen and discarded.
    pub fn ignore_input(&mut self) {
        if let Some(session) = &mut self.session {
            session.ignore_input();
        }
    }

    /// True when no lesson is in flight on the typing screen.
    pub fn is_idle(&self) -> bool {
        self.session.is_none()
    }

    /// The character the typist must press next, if a lesson is running.
    pub fn expected(&self) -> Option<char> {
        self.session.as_ref().and_then(TypingSession::expected)
    }

    /// Running totals of the current session, if any.
    pub fn stats(&self) -> Option<SessionStats> {
        self.session.as_ref().map(TypingSession::stats)
    }

    /// The host legend to draw under the target characters, when emulating.
    pub fn legend(&self) -> Option<&Emulator> {
        self.config.emulate.then_some(&self.emulator)
    }

    /// The characters a keystroke can actually produce; everything else is
    /// drawn as unreachable.
    pub fn reachable_chars(&self) -> &BTreeSet<char> {
        &self.reachable_chars
    }
}

/// The next value after `current` in `list`, wrapping at either end. A value
/// that is not in the list at all steps to the first one, so a hand-edited
/// config with an unusual speed still cycles to something the screen offers.
fn step_in<T: Clone + PartialEq>(list: &[T], current: &T, forward: bool) -> T {
    let Some(at) = list.iter().position(|item| item == current) else {
        return list.first().cloned().unwrap_or_else(|| current.clone());
    };
    let next = if forward {
        (at + 1) % list.len()
    } else {
        (at + list.len() - 1) % list.len()
    };
    list[next].clone()
}

/// `on` / `off`, the way the settings screen shows a boolean.
fn on_off(value: bool) -> String {
    if value {
        "on".to_string()
    } else {
        "off".to_string()
    }
}

/// The next choice after `current` in `list`, wrapping at either end.
fn step(list: &[Option<String>], current: &Option<String>, forward: bool) -> Option<String> {
    let at = list.iter().position(|c| c == current).unwrap_or(0);
    let next = if forward {
        (at + 1) % list.len()
    } else {
        (at + list.len() - 1) % list.len()
    };
    list[next].clone()
}

/// The day count of a civil date, and back (Howard Hinnant's `days_from_civil`
/// and `civil_from_days`). Keeping the pair here means a timestamp needs no date
/// crate: the record only ever carries RFC 3339 in UTC.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// An epoch millisecond as RFC 3339 in UTC, the form a `TestRecord` records.
pub(crate) fn rfc3339(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or(i64::MAX);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Parse the `YYYY-MM-DDTHH:MM:SSZ` form back to epoch milliseconds. Anything
/// else (a hand-edited line, a future offset form) is `None`, which the caller
/// treats as "no timestamp" rather than as an error.
pub(crate) fn parse_rfc3339(ts: &str) -> Option<u64> {
    let bytes = ts.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> { ts.get(from..to)?.parse::<i64>().ok() };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, u32::try_from(month).ok()?, u32::try_from(day).ok()?);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(u64::try_from(secs.max(0) * 1000).unwrap_or(0))
}

/// The alphabet a lesson may use: every character a keystroke can actually
/// produce, never more.
///
/// When emulating, that is what [`Emulator::translate`] can return, which is
/// level-aware: a target altgr legend on a spot where the host has a plain
/// letter is *not* in the alphabet, because pressing that key can never produce
/// it. Without emulation the host *is* the board, so every legend of the target
/// counts.
fn chars_reachable(layout: &Layout, emulator: &Emulator, emulate: bool) -> BTreeSet<char> {
    if emulate {
        return emulator.reachable_chars();
    }
    layout
        .keys
        .values()
        .flat_map(|key| [Some(key.base), key.shift, key.altgr])
        .flatten()
        .collect()
}

/// Copy a profile that could not be read to `<profile>.corrupt` before a fresh
/// one replaces it, so the progress it held is not destroyed without a trace.
fn backup_corrupt(path: &Path) -> io::Result<PathBuf> {
    let mut name = path.as_os_str().to_owned();
    name.push(".corrupt");
    let copy = PathBuf::from(name);
    io::copy(
        &mut io::BufReader::new(std::fs::File::open(path)?),
        &mut std::fs::File::create(&copy)?,
    )?;
    Ok(copy)
}

fn note_text(note: Note) -> String {
    match note {
        Note::FallbackToPseudo => "too few usable words - drilling pseudo words".to_string(),
        Note::FullAlphabetSentences => {
            "too few usable sentences - every letter allowed".to_string()
        }
        Note::SentencesDropped { dropped, total } => {
            format!("{dropped} of {total} sentences skipped: the unlocked keys cannot type them")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A scratch `Paths` under the system temp dir; removed when dropped.
    struct Scratch {
        paths: Paths,
        base: PathBuf,
    }

    impl Scratch {
        fn new() -> Scratch {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let base =
                std::env::temp_dir().join(format!("keytle-app-{}-{}", std::process::id(), id));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            Scratch {
                paths: Paths {
                    config_dir: base.join("config"),
                    data_dir: base.join("data"),
                },
                base,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn app(scratch: &Scratch) -> App {
        App::new(Config::default(), &scratch.paths, 0).unwrap()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn esc_mid_lesson_abandons_without_finishing() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.start_lesson(0);
        assert!(app.session.is_some());
        let first = app.lesson.as_ref().unwrap().text.chars().next().unwrap();
        app.handle_key(key(KeyCode::Char(first)), 100);
        let action = app.handle_key(key(KeyCode::Esc), 200);
        assert_ne!(action, Action::Finish);
        assert!(app.is_idle(), "esc must drop the session");
        assert_eq!(app.screen, Screen::Typing);
        assert_eq!(app.profile.tests_completed, 0, "an abort is not recorded");
        assert!(app.notice.as_deref().unwrap().contains("abandoned"));
    }

    #[test]
    fn q_quits_only_when_idle() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        assert_eq!(app.handle_key(key(KeyCode::Char('q')), 0), Action::Quit);
        app.start_lesson(0);
        // While a lesson runs, `q` is a letter, never a quit.
        assert_ne!(app.handle_key(key(KeyCode::Char('q')), 10), Action::Quit);
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 20),
            Action::Quit
        );
    }

    #[test]
    fn space_on_the_idle_screen_starts_a_lesson_and_charges_nothing() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        assert!(app.is_idle());
        let action = app.handle_key(key(KeyCode::Char(' ')), 0);
        assert_eq!(action, Action::StartLesson);
        assert!(app.session.is_some(), "the lesson is running");
        assert_eq!(
            app.session.as_ref().unwrap().cursor(),
            0,
            "the space is the way in, not the first keystroke"
        );
        assert!(app.last_miss.is_none());
        assert_eq!(
            app.stats().unwrap().accuracy,
            1.0,
            "nothing has been typed yet, so nothing has gone wrong"
        );
    }

    #[test]
    fn space_on_the_results_screen_starts_the_next_lesson_and_charges_nothing() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        finish_one_lesson(&mut app, 0);
        let action = app.handle_key(key(KeyCode::Char(' ')), 20_000);
        assert_eq!(action, Action::StartLesson);
        assert_eq!(app.session.as_ref().unwrap().cursor(), 0);
        assert!(app.last_miss.is_none());
    }

    #[test]
    fn a_space_inside_a_lesson_is_still_a_keystroke() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.config.emulate = false;
        // A lesson whose first space is early: typing the space has to be scored
        // like any other character, so the idle-only shortcut cannot swallow it.
        app.start_lesson(0);
        let text = app.lesson.as_ref().unwrap().text.clone();
        let upto = text.find(' ').expect("a lesson of words has a space") + 1;
        for (i, ch) in text.chars().take(upto).enumerate() {
            app.handle_key(key(KeyCode::Char(ch)), 100 + i as u64);
        }
        assert_eq!(
            app.session.as_ref().unwrap().cursor(),
            upto,
            "the space advanced the cursor"
        );
        assert!(app.last_miss.is_none());
    }

    #[test]
    fn tab_restarts_the_lesson() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.start_lesson(0);
        let started = app.lesson_started_ms;
        let action = app.handle_key(key(KeyCode::Tab), 500);
        assert_eq!(action, Action::StartLesson);
        assert_eq!(app.lesson_started_ms, 500);
        assert_ne!(started, app.lesson_started_ms);
        assert!(app.session.is_some());
    }

    #[test]
    fn typing_the_whole_lesson_finishes_exactly_once() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.config.emulate = false;
        app.start_lesson(0);
        let text = app.lesson.as_ref().unwrap().text.clone();
        let mut finishers = 0;
        for (i, ch) in text.chars().enumerate() {
            let action = app.handle_key(key(KeyCode::Char(ch)), 100 + i as u64);
            if action == Action::Finish {
                finishers += 1;
                app.finish_lesson(100 + i as u64);
            }
        }
        assert_eq!(finishers, 1);
        assert_eq!(app.screen, Screen::Results);
        assert_eq!(app.profile.tests_completed, 1);
        assert!(app.last_stats.unwrap().accuracy > 0.99);

        // Exactly one JSONL line, and it is a well-formed v1 record that names
        // the test the results screen is showing.
        let path = scratch.paths.tests_file();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            raw.lines().count(),
            1,
            "one finished lesson, one line:\n{raw}"
        );
        assert_eq!(
            raw.matches('\n').count(),
            1,
            "the line ends with one newline"
        );
        let records = stats::read_all(&path).unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.v, keytle_core::stats::RECORD_VERSION);
        assert!(
            parse_rfc3339(&record.ts).is_some(),
            "ts is RFC 3339: {}",
            record.ts
        );
        assert_eq!(record.layout, app.config.layout);
        assert_eq!(record.host, app.config.host_layout);
        assert_eq!(record.lang, app.config.language);
        assert_eq!(record.mode, app.config.mode);
        assert!(record.wpm > 0.0 && record.duration_ms > 0);
        assert!(!record.keys.is_empty(), "per-key evidence is recorded");
        assert_eq!(record.unlocked_before, 4);
        assert_eq!(
            record.unlocked_after,
            u32::try_from(app.profile.unlocked.len()).unwrap()
        );
        assert_eq!(app.records.len(), 1, "the app remembers what it wrote");
    }

    #[test]
    fn a_fluent_lesson_unlocks_a_burst_and_the_notice_names_every_letter() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        finish_one_lesson(&mut app, 0);
        // The typing helper is fast and perfect, so the lesson earns the whole
        // burst: the four starting letters plus the next three in the order.
        let earned: BTreeSet<char> = "etaoins".chars().collect();
        assert_eq!(app.profile.unlocked, earned);
        let notice = app.notice.as_deref().unwrap_or_default();
        assert!(
            notice.contains("unlocked i, n, s"),
            "the notice names the burst: {notice}"
        );
        assert!(
            app.last_unlock.is_none(),
            "a cleared gate is not shown as a pending unlock on the results screen"
        );
        assert_eq!(app.records.last().unwrap().unlocked_after, 7);
    }

    #[test]
    fn emulation_translates_the_host_character_by_position() {
        // qwerty host, Colemak-DH target: `e` sits where Colemak-DH puts `f`.
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        assert_eq!(app.emulator.translate('e'), Some('f'));
        app.start_lesson(0);
        // Force a one-character lesson so the translated char is unambiguous.
        app.session = Some(TypingSession::new("f", app.config.strict, 0));
        let action = app.handle_key(key(KeyCode::Char('e')), 100);
        assert_eq!(action, Action::Finish, "e on qwerty is f on Colemak-DH");
    }

    #[test]
    fn a_clamped_config_is_reported_on_the_settings_screen_once() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.note_adjustments(&["target_wpm 0 → 10".to_string()]);
        app.open_settings();
        assert_eq!(
            app.notice.as_deref(),
            Some("settings adjusted: target_wpm 0 → 10"),
            "the screen says what the file cost"
        );
        // Once: closing and reopening the screen does not repeat it.
        app.settings_move(1);
        app.handle_key(key(KeyCode::Esc), 0);
        app.open_settings();
        assert_eq!(app.notice, None, "a report is shown once, not as a banner");
    }

    #[test]
    fn an_out_of_range_config_is_clamped_before_it_reaches_the_drill() {
        let scratch = Scratch::new();
        let bad = Config {
            target_wpm: 0.0,
            lesson_words: 0,
            ..Config::default()
        };
        let mut app = App::new(bad, &scratch.paths, 0).unwrap();
        assert_eq!(app.config.target_wpm, keytle_core::config::MIN_TARGET_WPM);
        assert_eq!(
            app.config.lesson_words,
            keytle_core::config::MIN_LESSON_WORDS
        );
        assert!(app.config.target_interval_ms().is_finite());
        // And the lesson it generates is not empty.
        app.start_lesson(0);
        let text = app.lesson.as_ref().unwrap().text.clone();
        assert!(
            !text.trim().is_empty(),
            "lesson {text:?} has nothing to type"
        );
        app.note_adjustments(&["lesson_words 0 → 1".to_string()]);
        app.open_settings();
        assert_eq!(
            app.notice.as_deref(),
            Some("settings adjusted: lesson_words 0 → 1")
        );
    }

    #[test]
    fn saving_settings_writes_the_file_and_reloads_the_same_values() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.open_settings();
        app.settings_move(4); // emulate
        app.settings_cycle(0, true);
        assert!(!app.config.emulate, "the toggle took in memory");
        app.settings_move(3); // target wpm
        app.settings_cycle(0, true);
        let expected = app.config.clone();
        assert_eq!(expected.target_wpm, 100.0, "80 steps up to 100");

        app.save_settings(0).expect("save");
        let path = scratch.paths.config_file();
        assert!(path.is_file(), "{} was written", path.display());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("target_wpm = 100"), "{raw}");
        assert_eq!(
            Config::load(&path).unwrap(),
            expected,
            "the file holds what the screen showed"
        );
        assert_eq!(app.config, expected, "the app reloaded the same values");
    }

    #[test]
    fn a_corrupt_middle_line_is_surfaced_not_swallowed() {
        let scratch = Scratch::new();
        let path = scratch.paths.tests_file();
        std::fs::create_dir_all(scratch.paths.data_dir.clone()).unwrap();
        let line = r#"{"v":1,"ts":"2026-11-15T10:00:00Z","layout":"colemak-dh","host":"qwerty","emulated":true,"lang":"en","mode":"pseudo","lesson":0,"wpm":40.0,"raw_wpm":44.0,"accuracy":0.96,"duration_ms":30000,"keys":{},"unlocked_before":4,"unlocked_after":5}"#;
        std::fs::write(&path, format!("{line}\nnot a record\n{line}\n")).unwrap();

        let mut app = app(&scratch);
        let err = app
            .history_error()
            .expect("a corrupt middle line is an error, not an empty history");
        assert!(err.contains("history could not be read"), "{err}");
        assert!(err.contains("new tests are still recorded"), "{err}");
        assert!(err.contains("line 2"), "the bad line is named: {err}");

        // The trainer still runs, and the next finished lesson is appended.
        app.config.emulate = false;
        app.start_lesson(0);
        let text = app.lesson.as_ref().unwrap().text.clone();
        for (i, ch) in text.chars().enumerate() {
            if app.handle_key(key(KeyCode::Char(ch)), 100 + i as u64) == Action::Finish {
                app.finish_lesson(100 + i as u64);
            }
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), 4, "the new test landed:\n{raw}");
        assert_eq!(app.records.len(), 1, "the app keeps what it wrote itself");
    }

    /// Finish one whole lesson and leave the app on its results screen.
    fn finish_one_lesson(app: &mut App, now_ms: u64) {
        app.config.emulate = false;
        app.start_lesson(now_ms);
        let text = app.lesson.as_ref().unwrap().text.clone();
        for (i, ch) in text.chars().enumerate() {
            let at = now_ms + 100 + i as u64;
            if app.handle_key(key(KeyCode::Char(ch)), at) == Action::Finish {
                app.finish_lesson(at);
            }
        }
        assert_eq!(app.screen, Screen::Results);
    }

    #[test]
    fn a_results_screen_left_alone_starts_the_next_lesson() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        finish_one_lesson(&mut app, 0);
        let shown = app.clock_ms;
        assert_eq!(
            app.tick(shown + AUTO_NEXT_MS - 1),
            Action::Redraw,
            "not yet"
        );
        assert_eq!(app.screen, Screen::Results);
        assert_eq!(
            app.auto_next_in_ms(),
            Some(1),
            "the screen counts the last millisecond down"
        );
        assert_eq!(app.tick(shown + AUTO_NEXT_MS), Action::StartLesson);
        assert_eq!(app.screen, Screen::Typing, "the results gave way");
        assert!(app.session.is_some(), "and a lesson is running");
        assert_eq!(app.auto_next_in_ms(), None, "nothing left to count");
    }

    #[test]
    fn a_key_on_the_results_screen_holds_the_next_lesson_back() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        finish_one_lesson(&mut app, 0);
        let shown = app.clock_ms;
        // Reading a result is not the same as being finished with it. A letter
        // would start the next lesson (that is the point of the drill), so a
        // non-letter key is what holds the countdown.
        let resumed = shown + AUTO_NEXT_MS - 500;
        app.handle_key(key(KeyCode::Left), resumed);
        assert_eq!(app.screen, Screen::Results);
        assert_eq!(
            app.tick(shown + AUTO_NEXT_MS),
            Action::Redraw,
            "the clock restarted"
        );
        assert_eq!(app.screen, Screen::Results);
        assert_eq!(app.tick(resumed + AUTO_NEXT_MS), Action::StartLesson);
    }

    #[test]
    fn auto_next_off_leaves_the_results_up_indefinitely() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.config.auto_next = false;
        finish_one_lesson(&mut app, 0);
        assert_eq!(app.auto_next_in_ms(), None);
        assert_eq!(app.tick(app.clock_ms + 10 * AUTO_NEXT_MS), Action::Redraw);
        assert_eq!(app.screen, Screen::Results);
    }

    #[test]
    fn a_letter_on_the_results_screen_starts_the_next_lesson_with_it() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        finish_one_lesson(&mut app, 0);
        app.config.emulate = false;
        // The next lesson is drawn from the same alphabet; any letter the
        // profile allows is a legal first keystroke.
        let first = app
            .profile
            .unlocked
            .iter()
            .copied()
            .find(|ch| ch.is_alphabetic())
            .unwrap();
        app.handle_key(key(KeyCode::Char(first)), AUTO_NEXT_MS / 2);
        assert_eq!(app.screen, Screen::Typing, "typing starts the next lesson");
        assert!(app.session.is_some());
        assert!(
            app.stats().unwrap().duration_ms == 0,
            "the keystroke was typed"
        );
    }

    #[test]
    fn the_settings_screen_has_a_row_for_every_setting_and_cycles_them() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.open_settings();
        assert_eq!(app.settings_values().len(), SETTINGS_ROWS.len());
        let before = app.config.auto_next;
        app.settings_row = SETTINGS_ROWS.len() - 1;
        app.settings_cycle(0, true);
        assert_eq!(app.config.auto_next, !before, "the last row toggles");
    }

    #[test]
    fn the_home_summary_reads_the_configured_pair_and_mode() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        assert_eq!(app.home_summary().tests, 0, "a fresh install has no tests");
        finish_one_lesson(&mut app, 0);
        let summary = app.home_summary();
        assert_eq!(summary.tests, 1, "a test counts as soon as it is recorded");
        assert!(summary.latest_wpm > 0.0, "{summary:?}");
        // Typed instantly in this test, so it is under the charting floor: the
        // panel counts it but does not crown it as a personal best.
        assert_eq!(summary.best_wpm, None);

        // A test at a human pace is comparable, and becomes the best.
        let mut keys = std::collections::BTreeMap::new();
        keys.insert(
            'e',
            keytle_core::typing::KeyAgg {
                hits: 60,
                misses: 1,
                shift_misses: 0,
                mean_dt: 150,
            },
        );
        app.records.push(keytle_core::stats::TestRecord {
            v: keytle_core::stats::RECORD_VERSION,
            ts: "2026-11-16T10:00:00Z".to_string(),
            layout: app.config.layout.clone(),
            host: app.config.host_layout.clone(),
            emulated: app.config.emulate,
            lang: app.config.language.clone(),
            mode: app.config.mode,
            lesson: 1,
            wpm: 61.0,
            raw_wpm: 63.0,
            accuracy: 0.98,
            duration_ms: 60_000,
            keys,
            unlocked_before: 4,
            unlocked_after: 5,
        });
        let summary = app.home_summary();
        assert_eq!(summary.tests, 2);
        assert_eq!(summary.best_wpm, Some(61.0));
        // The weakest keys name letters, never the space bar.
        assert!(
            summary.weakest.iter().all(|row| !row.ch.is_whitespace()),
            "{:?}",
            summary.weakest
        );
    }

    #[test]
    fn a_notice_clears_itself_after_three_seconds() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.notice = Some("saved".to_string());
        app.tick(1_000);
        assert!(app.notice.is_some(), "the first tick only starts the clock");
        app.tick(1_000 + NOTICE_MS - 1);
        assert!(app.notice.is_some(), "long enough to read");
        app.tick(1_000 + NOTICE_MS);
        assert_eq!(app.notice, None, "the hints get their line back");
    }

    #[test]
    fn the_saved_settings_notice_is_not_a_permanent_banner() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.handle_key(key(KeyCode::Char(',')), 0);
        app.handle_key(key(KeyCode::Esc), 0);
        assert_eq!(app.screen, Screen::Typing);
        assert!(
            app.notice
                .as_deref()
                .unwrap_or_default()
                .contains("settings saved"),
            "leaving says where it wrote: {:?}",
            app.notice
        );
        let shown = app.clock_ms;
        app.tick(shown); // the loop's next pass starts the countdown
        assert!(app.notice.is_some());
        app.tick(shown + NOTICE_MS);
        assert_eq!(app.notice, None, "the key hints are visible again");
    }

    #[test]
    fn esc_on_settings_keeps_the_edits_and_writes_them() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        let before = app.config.clone();
        app.open_settings();
        app.settings_move(6);
        app.settings_cycle(0, true);
        let edited = app.config.clone();
        assert_ne!(edited.lesson_words, before.lesson_words);
        app.handle_key(key(KeyCode::Esc), 0);
        assert_eq!(app.screen, Screen::Typing);
        assert_eq!(
            app.config, edited,
            "esc leaves with the edits, not against them"
        );
        assert_eq!(
            Config::load(&scratch.paths.config_file()).unwrap(),
            edited,
            "and the next start loads exactly what the screen showed"
        );
    }

    #[test]
    fn the_emulate_row_reaches_the_typing_and_survives_a_restart() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        assert_eq!(
            app.emulator.translate('e'),
            Some('f'),
            "qwerty e is colemak f"
        );
        app.handle_key(key(KeyCode::Char(',')), 0);
        for _ in 0..4 {
            app.handle_key(key(KeyCode::Char('j')), 0);
        }
        app.handle_key(key(KeyCode::Char(' ')), 0);
        assert!(
            !app.config.emulate,
            "space toggled the row under the cursor"
        );
        app.handle_key(key(KeyCode::Esc), 0);
        assert!(!app.config.emulate, "leaving kept it, it was not reverted");

        // A fresh launch, as the next start would be, types e as e.
        let saved = Config::load(&scratch.paths.config_file()).unwrap();
        assert!(!saved.emulate, "the file kept it: {:?}", saved.emulate);
        let mut app = App::new(saved, &scratch.paths, 0).unwrap();
        app.start_lesson(0);
        app.session = Some(TypingSession::new("e", app.config.strict, 0));
        let action = app.handle_key(key(KeyCode::Char('e')), 100);
        assert_eq!(action, Action::Finish, "with emulation off, e is e");
    }

    #[test]
    fn h_and_l_step_the_settings_value_by_keys() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.handle_key(key(KeyCode::Char(',')), 0);
        assert_eq!(app.screen, Screen::Settings);
        // Row 0 is the layout: `l` steps forward, `h` steps back to it.
        let first = app.config.layout.clone();
        app.handle_key(key(KeyCode::Char('l')), 0);
        assert_ne!(app.config.layout, first, "l switched the layout");
        app.handle_key(key(KeyCode::Char('h')), 0);
        assert_eq!(app.config.layout, first, "h stepped back");
        // j/k move between rows and wrap at the ends.
        for _ in 0..SETTINGS_ROWS.len() {
            app.handle_key(key(KeyCode::Char('j')), 0);
        }
        assert_eq!(app.settings_row(), 0, "the cursor wrapped back to the top");
        app.handle_key(key(KeyCode::Esc), 0);
        assert_eq!(app.config.layout, first, "the layout stayed where h put it");
    }

    #[test]
    fn w_saves_mid_screen_and_leaving_saves_the_rest() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.handle_key(key(KeyCode::Char(',')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0);
        app.handle_key(key(KeyCode::Char('j')), 0); // lesson words
        app.handle_key(key(KeyCode::Char(' ')), 0);
        assert_eq!(app.config.lesson_words, 30, "space stepped the value");
        app.handle_key(key(KeyCode::Char('w')), 0);
        let path = scratch.paths.config_file();
        assert!(path.is_file(), "w wrote {}", path.display());
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("lesson_words = 30"), "{saved}");

        // Editing after the save and leaving with esc writes the rest, so the
        // file never lags behind the screen and a stray esc cannot revert.
        app.handle_key(key(KeyCode::Char(' ')), 0);
        assert_eq!(app.config.lesson_words, 40);
        app.handle_key(key(KeyCode::Esc), 0);
        assert_eq!(app.screen, Screen::Typing);
        let last = std::fs::read_to_string(&path).unwrap();
        assert_ne!(last, saved, "esc wrote the later edit too: {last}");
        assert_eq!(Config::load(&path).unwrap().lesson_words, 40);
    }

    #[test]
    fn switching_layout_loads_the_profile_for_the_new_pair() {
        let scratch = Scratch::new();
        let config = Config {
            language: "fr".to_string(),
            ..Config::default()
        };
        let mut app = App::new(config, &scratch.paths, 0).unwrap();
        // Give colemak-dh a history the bepo profile must not inherit.
        app.profile.unlocked.insert('z');
        app.profile.tests_completed = 7;
        app.profile
            .save(&scratch.paths.profile_file("colemak-dh", "fr"))
            .unwrap();

        app.switch_layout("bepo", 0).expect("bepo is bundled");
        assert_eq!(app.config.layout, "bepo");
        assert_eq!(app.layout.id, "bepo");
        assert_eq!(app.profile.layout, "bepo");
        assert_eq!(app.profile.lang, "fr");
        assert_eq!(app.profile.tests_completed, 0, "no tests carried over");
        let fresh = Profile::new(&app.layout, "fr", 0);
        assert_eq!(
            app.profile.unlocked, fresh.unlocked,
            "bepo.fr's own alphabet"
        );
        assert!(
            !app.profile.unlocked.contains(&'z'),
            "colemak's unlock stayed behind"
        );
        let colemak: BTreeSet<char> =
            [
                Profile::load(&scratch.paths.profile_file("colemak-dh", "fr"))
                    .unwrap()
                    .unlocked,
            ]
            .into_iter()
            .flatten()
            .collect();
        assert_ne!(
            app.profile.unlocked, colemak,
            "the two pairs' unlocked sets are not the same"
        );
        // The pair's own file exists now, and it is the one the app reads.
        let path = scratch.paths.profile_file("bepo", "fr");
        assert!(path.is_file(), "{} was created", path.display());
        assert_eq!(Profile::load(&path).unwrap().layout, "bepo");
    }

    #[test]
    fn switching_language_loads_that_language_s_profile() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.profile.unlocked.insert('z');
        app.switch_language("fr", 0).expect("fr is bundled");
        assert_eq!(app.config.language, "fr");
        assert_eq!(app.profile.lang, "fr");
        assert!(!app.profile.unlocked.contains(&'z'));
        assert!(scratch.paths.profile_file("colemak-dh", "fr").is_file());
    }

    #[test]
    fn question_mark_opens_help_and_esc_comes_back() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.handle_key(key(KeyCode::Char('?')), 0);
        assert_eq!(app.screen, Screen::Help);
        app.handle_key(key(KeyCode::Esc), 0);
        assert_eq!(app.screen, Screen::Typing);
        // …and from the dashboard, it returns to the dashboard.
        app.open_stats();
        app.handle_key(key(KeyCode::Char('?')), 0);
        assert_eq!(app.screen, Screen::Help);
        app.handle_key(key(KeyCode::Char('?')), 0);
        assert_eq!(app.screen, Screen::Stats);
    }

    #[test]
    fn no_key_can_unlock_or_pin_a_letter_by_hand() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        let before = app.profile.unlocked.clone();
        // `u` and `l` used to unlock and pin. Now they are just letters: on the
        // idle screen they start a lesson like any other character, and they
        // unlock nothing outside the rule.
        app.handle_key(key(KeyCode::Char('u')), 0);
        app.handle_key(key(KeyCode::Char('l')), 10);
        assert!(app.session.is_some(), "they are letters, and letters type");
        assert_eq!(app.profile.unlocked, before, "unlocks are the rule's alone");
        assert!(
            !app.notice.as_deref().unwrap_or("").contains("unlocked"),
            "no notice claims an unlock: {:?}",
            app.notice
        );
        // Nor can the profile be moved out of step from outside: the file still
        // holds what the engine decided at start-up.
        let saved = Profile::load(
            &scratch
                .paths
                .profile_file(&app.config.layout, &app.config.language),
        )
        .expect("the profile was written at start-up");
        assert_eq!(saved.unlocked, before);
    }

    #[test]
    fn the_french_rung_skips_an_accent_the_host_cannot_type() {
        let scratch = Scratch::new();
        let config = Config {
            language: "fr".to_string(),
            ..Config::default()
        };
        // qwerty host, colemak-dh target: é and ç are altgr legends there, and a
        // qwerty board has no altgr level - so no keystroke can ever produce them.
        let mut app = App::new(config, &scratch.paths, 0).unwrap();
        assert!(app.layout.contains_char('é'), "colemak-dh carries é");
        assert!(
            !app.emulator.is_char_reachable('é'),
            "but the host cannot type it"
        );
        assert!(
            !app.reachable_chars.contains(&'é'),
            "so it is not in the practice alphabet"
        );
        assert!(!app.reachable_chars.contains(&'ç'));

        // With the letters and the punctuation rung done, the French rung would
        // have offered é before: it has to skip it instead of unlocking a
        // character the learner can never type.
        let punctuation = ['\'', ',', '.', ';', ':', '!', '?'];
        app.profile.unlocked = app
            .layout
            .unlock_order_for("fr")
            .into_iter()
            .chain(punctuation)
            .collect();
        assert_eq!(
            app.profile
                .next_key(&app.layout, "fr", &app.reachable_chars),
            None,
            "the rung ends instead of naming an untypeable accent"
        );
        let outcome = app.unlock_outcome();
        assert_ne!(outcome.next, Some('é'), "é must never be the next key");
        assert!(outcome.next.is_none(), "got {:?}", outcome.next);
    }

    #[test]
    fn a_first_run_with_no_profile_says_nothing() {
        let scratch = Scratch::new();
        let path = scratch.paths.profile_file("colemak-dh", "en");
        assert!(!path.exists(), "a clean data dir has no profile");

        let app = App::new(Config::default(), &scratch.paths, 0).unwrap();

        assert_eq!(
            app.notice, None,
            "a missing profile is a first run, not a loss"
        );
        assert!(path.is_file(), "the fresh profile is still written back");
        let mut name = path.as_os_str().to_owned();
        name.push(".corrupt");
        assert!(!PathBuf::from(name).exists(), "and nothing is backed up");
    }

    #[test]
    fn a_corrupt_profile_is_backed_up_and_reported() {
        let scratch = Scratch::new();
        let path = scratch.paths.profile_file("colemak-dh", "en");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"v\":1,\"unlocked\":[\"t").unwrap();

        let app = App::new(Config::default(), &scratch.paths, 0).unwrap();
        let notice = app.notice.clone().expect("the loss is not silent");
        assert!(notice.contains("could not be read"), "{notice}");

        // The unreadable file survives as `<profile>.corrupt` …
        let mut name = path.as_os_str().to_owned();
        name.push(".corrupt");
        let backup = PathBuf::from(name);
        assert!(backup.is_file(), "{} was kept", backup.display());
        assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            "{\"v\":1,\"unlocked\":[\"t",
            "the copy is byte for byte what could not be parsed"
        );
        // … and the app runs on a fresh profile it has written back.
        assert_eq!(app.profile.tests_completed, 0);
        assert_eq!(Profile::load(&path).unwrap().unlocked, app.profile.unlocked);
    }

    #[test]
    fn a_keypress_at_a_level_the_target_lacks_is_reported_not_charged() {
        let scratch = Scratch::new();
        let mut app = app(&scratch);
        app.start_lesson(0);
        app.session = Some(TypingSession::new("f", app.config.strict, 0));
        // é is not typeable on a qwerty host, so this is not a typo: the stroke
        // is ignored - and the learner is told, rather than left wondering.
        let action = app.handle_key(key(KeyCode::Char('é')), 100);
        assert_eq!(action, Action::Redraw);
        let notice = app.notice.clone().expect("an ignored stroke is said");
        assert!(notice.contains("ignored"), "{notice}");
        let session = app.session.as_ref().unwrap();
        let stats = session.stats();
        assert!(
            stats
                .per_key
                .values()
                .all(|agg| agg.misses == 0 && agg.hits == 0),
            "nothing was charged against the alphabet"
        );
    }

    #[test]
    fn a_user_corpus_file_is_loaded_by_the_app() {
        let scratch = Scratch::new();
        let baseline = app(&scratch).corpus.words.len();
        let dir = scratch.paths.corpora_dir().join("en");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("words.txt"), "zorblat 7\n").unwrap();

        let mut app = app(&scratch);
        assert_eq!(app.corpus.words.len(), baseline + 1);
        assert!(app.corpus.words.iter().any(|word| word.text == "zorblat"));
        // A language switch at runtime reloads through the same directory.
        app.switch_language("fr", 0).unwrap();
        app.switch_language("en", 0).unwrap();
        assert!(
            app.corpus.words.iter().any(|word| word.text == "zorblat"),
            "the user corpus survives the round trip"
        );
    }

    #[test]
    fn a_user_layout_file_is_offered_by_the_app() {
        let scratch = Scratch::new();
        let dir = scratch.paths.layouts_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // A real board with a new id: the loader rejects an id/file-name clash.
        let source = keytle_core::layouts::bundled_source("qwerty")
            .unwrap()
            .replace("id = \"qwerty\"", "id = \"scratch-qwerty\"")
            .replace("name = \"QWERTY (US)\"", "name = \"Scratch QWERTY\"");
        std::fs::write(dir.join("scratch-qwerty.toml"), source).unwrap();

        let config = Config {
            layout: "scratch-qwerty".to_string(),
            ..Config::default()
        };
        let app = App::new(config, &scratch.paths, 0).unwrap();
        assert_eq!(
            app.layout.id, "scratch-qwerty",
            "the app runs the user board"
        );
        let ids = layouts::available(&app.paths.layouts_dir());
        assert!(ids.iter().any(|id| id == "scratch-qwerty"), "{ids:?}");
    }

    #[test]
    fn unreachable_layout_fails_loudly() {
        let scratch = Scratch::new();
        let config = Config {
            layout: "no-such-layout".to_string(),
            ..Config::default()
        };
        match App::new(config, &scratch.paths, 0) {
            Err(AppError::Layout { id, .. }) => assert_eq!(id, "no-such-layout"),
            Err(other) => panic!("wrong error: {other}"),
            Ok(_) => panic!("a missing layout must not start the TUI"),
        }
    }
}
