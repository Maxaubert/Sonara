//! The pure L3 rules: turns, streamed prose, decisions, earcons, mute and
//! summaries. No threads, no clock, no reader: every input returns the
//! `Action`s the driver (`Agent`) carries out with L2, and time comes in as
//! the `Timer`s it asked for. Ported from the Python daemon's `ingest.py`,
//! `controls.py` and `summary/` (pipeline and reorder buffer); issue numbers
//! name the Python regressions each rule guards.
//!
//! Rules (binding for `Agent` and the `agent` protocol extension):
//! - **Turns.** `turn_start` begins a new turn on a channel: its unread
//!   text is dropped and its item cut (`Action::Wipe`), the prose assembler
//!   restarts, summary work for the old turn is cancelled and a question
//!   awaiting an answer is forgotten. A message stamped with `t` (its
//!   sender's start time) older than the channel's last `turn_start` is
//!   late text from the previous turn and is dropped (#174), as is one
//!   naming an earlier `turn`; unstamped messages are never stale. A
//!   `turn_start` older than the last one is itself dropped.
//! - **Prose** (`stream`) goes through the streaming assembler; each
//!   finished chunk is spoken in the channel (append) as `read_mode`
//!   says (#222): `immediate` at once; `queue` held below `minqueue` until
//!   the batch is big enough or the turn ends, a tool runs or a decision
//!   arrives (context first); `done` held until the turn ends or a decision
//!   arrives (context first), a tool run does not release it; `final`
//!   holds as `done` and reads only the final reply (below). At verbosity `skip_code` a
//!   code block's summary is recorded but not spoken; at `read_code` and
//!   `everything` it is spoken and the block read line by line after it
//!   (#290, #292); summary mode records
//!   prose for the recap.
//! - **Delta order** (#286, `DeltaOrder`): a block's deltas go to the
//!   assembler in `index` order whatever order they arrive in; one ahead of
//!   a missing index waits at most `DELTA_GAP` (or until the turn end, a
//!   decision, a tool announcement or the next block), then what waited
//!   goes in order without it. Nothing is dropped for its order.
//! - **turn_end** plays `turn_done` and releases held prose (the turn ends
//!   at this signal, not at a block's `final`).
//! - **Final reply only** (`read_mode` `final`): the text Claude writes
//!   between tool runs is not read, only the reply after the last one.
//!   The hook's `Stop` names that reply (`reply`, from Claude Code's
//!   `last_assistant_message`): the `turn_end` drops the held prose, reads
//!   the reply instead, and drops the reply's own blocks that race the
//!   `turn_end` (compared by letters and digits). It waits for `Stop`
//!   because of the hook order: the text before a tool reaches the
//!   runtime after that tool's `PreToolUse`, so a tool run cannot mark
//!   where the chatter ends. Without a `reply` (an older Claude Code)
//!   the turn end reads what was held, as `done`. A reply under
//!   `SHORT_REPLY` words after a message of `LONG_BEFORE` or more (the
//!   hook's `before_reply`, the text of the turn's last message with a
//!   tool) is read after that message. A question's lead-in
//!   drops the prose held before it (a question with none drops it at
//!   the question), as does a plan; a permission prompt is read on its
//!   own and keeps the held prose for the turn end. A flushed reply stays
//!   skipped. The same holds for the prose kept for a summary. A reply
//!   woken after the turn end that is prose only is read as it comes; its
//!   own `turn_end` reads only what is left of it.
//! - **Whole messages** (#235, `set_whole_messages`, which the driver sets
//!   from the reader's engine: send mode `message`): every release of prose
//!   is ONE `Speak`, the chunks joined with a space and paragraphs (a blank
//!   line, or a new block) with a blank line, so the engine gets one
//!   request: the turn end in `done`, a batch in `queue`, the prose before
//!   a decision or a tool run (which releases what is held but does not
//!   lift the batch or paragraph rule for the rest of the turn). In
//!   `immediate` the release point is the end
//!   of a paragraph (its blank line or its block's `final`), so reading
//!   starts after the first paragraph and each paragraph is one request.
//!   Decisions and tool announcements stay their own (short) `Speak`: a
//!   decision is read with priority, ahead of other sessions.
//! - **Decisions** (`ask`) are spoken with priority: the driver puts the
//!   channel ahead of the others once the message being read ends (#305). A question plays
//!   `choice` (once while one is unanswered, but again for the question of
//!   another `tool_use_id`) and marks the channel as
//!   awaiting an answer; the permission prompt that the same question also
//!   fires is then dropped, earcon and text, and consumes the mark (#11).
//!   A permission otherwise plays `permission`; a plan has no earcon (the
//!   user removed it). A tool running (not a subagent's, nor one that started
//!   before the decision, `late_tool`), an answer or a new turn clears the
//!   mark. An `ask` with a `tool_use_id` whose question (that id and its
//!   place in the set) was applied already this turn is dropped, earcon
//!   and text (a batch delivered twice).
//! - **Lead-in once.** The text before a question reaches the runtime up
//!   to three times, in any order: `MessageDisplay` blocks (`stream`), the
//!   hook's `lead_in` (its message's text blocks joined with a blank line)
//!   and the late lead-in (#360). It is voiced exactly once: the turn keeps
//!   each block taken for reading (raw text folded, letters and digits
//!   only; spoken or held to be spoken, never text a flush skipped or held
//!   text dropped unspoken), and a lead-in reads only its parts (split at
//!   blank lines) not found there (whole block, or inside the turn's text
//!   from `ECHO_MIN` folded characters). A part that starts with a block
//!   taken (its first deltas came before the lead-in, the last ones after
//!   it, #286) reads only the rest. A lead-in read already still ends the
//!   open block, so the sentence the assembler holds is read before the
//!   question. A `stream` block after a lead-in, or the rest of the block
//!   open when it came, is held while its text so far is inside a lead-in
//!   the lead-in path read, and judged when it ends (`final`, the next
//!   block) or at a decision, a tool or the turn end: a repeat is dropped,
//!   anything else is read in full. A `turn_start` forgets all of it. A
//!   turn that wakes without one (`take_new_turn`, #243) keeps it: its
//!   text and lead-in reach the runtime before the tool or question that
//!   starts it, so forgetting there would read them again. Its lead-in
//!   is dropped, then, when the last reply read the same text.
//! - **Question sets** (#283): an `ask` carrying `set` (index, size) with a
//!   size of two or more is one question of a set (Claude Code shows them
//!   one at a time). Only the first is spoken, as "Question 1 of N." with
//!   the set's notes and hints (which ride on it); the others are kept and
//!   leave a note. A lone question is a set of one, not numbered. The driver binds the L2 entry that shows the set
//!   (`bind_question`); `navigate` moves it to another question
//!   (`Step::Next`, `Step::Previous`; before that entry was taken, both go
//!   to question 1) and `rewind_questions` back to question 1 (Up). Each
//!   question it lands on is read with the notes, the hint at verbosity
//!   `everything` and the once hint if the channel never got it. An answer,
//!   a tool running, a new turn or another question forgets the set; a
//!   flush or a stop keeps it, so the user can still navigate.
//! - **Stop and flush.** `control stop` catches every channel up;
//!   `flush` (the flush hotkey, #228) the session being read: its held
//!   prose, the prose kept for its summary and its summary work are
//!   dropped; the decisions waiting for that summary are spoken now and a
//!   question keeps its mark (a flush answers nothing). Stop drops those
//!   decisions. The rest of the flushed reply is skipped too: prose and
//!   tool announcements arriving before the session's next turn (a
//!   `turn_start`, or a tool or decision after its `turn_end`) are dropped (`dropped: flushed reply`); its decisions are still
//!   spoken. A later `turn_end` that names another `reply` is a woken turn
//!   of prose only (#343): that reply is read, in every read mode. With flush scope `all` the driver also calls `flush_ready`
//!   on every other session whose turn ended (the late prose of a reply it
//!   flushed is skipped the same way); a session still writing its reply
//!   (no `turn_end` yet) is untouched in both scopes.
//! - **Mute levels.** 1 silences agent speech (the driver also silences
//!   what is queued and playing), 2 also drops earcons. Muting never loses
//!   the session's latest message (#243): what would be spoken is
//!   `Action::Store`d instead, kept in the channel as its latest message
//!   but not read, so nothing is synthesized and no engine request goes
//!   out; unmuting reads nothing, and a switch to the session or Up reads
//!   it. Every rule above runs as usual while muted (read modes, whole
//!   messages, turn_start, flush), only the outcome is stored. Summaries
//!   are not made while muted: the prose kept for one is stored as it is
//!   (no summarizer run for text nobody hears now); a summary that lands
//!   while muted is stored. Two things started before a mute are read
//!   after an unmute: a summary already in flight (or a settle window
//!   armed) when muting that lands after unmuting is spoken, and in
//!   `read_mode` `done` prose held while muted is spoken by a `turn_end`
//!   that comes after the unmute (that turn ended unmuted).
//! - **Summaries** (opt in): see `Pipeline` below; the rules are the Python
//!   ones: settle window, lead-in digests before decisions, the decision
//!   hold with its cap, the hung-worker watchdog and the reorder buffer.
//! - **Notes** (#219): whatever the rules do not speak now (muted, a code
//!   block at `skip_code`, prose held by `read_mode`, a permission prompt
//!   of an unanswered question, what an answer, a stop or a flush drops,
//!   with the count and the reason, ...) leaves a `Note`, which
//!   the driver takes after each call (`take_notes`) for the
//!   troubleshooting log. Notes never change what is spoken.
use crate::decision::{self, AskKind, Choice};
use crate::earcon::Earcon;
use crate::settings::{ReadMode, Settings, Verbosity};
use sonara_core::assembler::{Chunk, ProseAssembler};
use sonara_core::code_speech::{CODE_LINE, CODE_START, SPOKEN};
use sonara_core::text::normalize_for_speech;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Duration;

/// A turn whose unvoiced prose is shorter than this (in characters) is
/// spoken as it is rather than summarized (a recap of a short message adds
/// nothing and risks spoken meta-text). A lead-in before a decision is
/// summarized even when short (#83).
pub const SUMMARY_MIN_CHARS: usize = 280;

/// Turn ids remembered per channel to drop their late text.
const RETIRED_TURNS: usize = 16;

/// What the driver carries out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Speak `text` in `channel` (appended to its batch). A decision is read
    /// before the other channels. A `release` (a summary, or the raw text
    /// standing in for one) is read whatever the background policy (the
    /// Python digest delivery's `authorize_replay`).
    Speak {
        channel: String,
        text: String,
        decision: bool,
        release: bool,
        /// What it is, for the troubleshooting log: `prose`, `question`,
        /// `permission`, `plan`, `tool` or `summary`.
        kind: &'static str,
    },
    /// Play an earcon.
    Earcon(Earcon),
    /// Drop the channel's unread text and cut its item if it is being read.
    /// `resume`: a new turn, which un-pauses the reader when the channel is
    /// the one the user is engaged with (and only then: the pause stays on
    /// when another channel gets a new turn, upstream #69).
    Wipe { channel: String, resume: bool },
    /// Muted (#243): keep `text` in `channel` as its latest message
    /// without reading it (`Channels::store`). Fields as `Speak`.
    Store {
        channel: String,
        text: String,
        decision: bool,
        kind: &'static str,
    },
    /// Mute: drop everything unread and cut the item playing.
    Silence,
    /// The channel's batch is over: what follows is a new latest message (a
    /// woken reply that came without a `turn_start`, #343).
    EndBatch { channel: String },
    /// Run the summarizer on a job; answer with `Rules::digest_done`.
    Summarize(Job),
    /// Call `Rules::fire(timer)` after `after`.
    Timer { after: Duration, timer: Timer },
}

/// A timer the rules asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Timer {
    /// The turn's settle window elapsed.
    Settle { channel: String, gen: u64 },
    /// The hold cap of a decision waiting for its lead-in summary.
    HoldCap { channel: String, decision: u64 },
    /// A turn-end summary is still out at twice the timeout.
    Watchdog { seq: u64 },
    /// Deltas held ahead of a missing one waited `DELTA_GAP` (#286).
    Gap { channel: String, gen: u64 },
    /// A question waited `LEAD_IN_WAIT` for its late lead-in (#360).
    LeadIn { channel: String, gen: u64 },
}

/// A question waiting for its late lead-in (#360).
#[derive(Debug)]
struct LeadInWait {
    /// The timer's generation.
    gen: u64,
    /// The question's `lead_in_id`.
    id: Option<String>,
}

/// How long a question whose lead-in comes later (`lead_in_pending`, #360)
/// waits for it. Claude Code writes the question to its transcript about a
/// second after `PreToolUse` (2026-10-26); past the wait the question is
/// read alone and a lead-in that still comes is dropped.
pub const LEAD_IN_WAIT: Duration = Duration::from_secs(2);

/// How long a delta that arrived ahead of a missing one waits for it
/// (#286). The hook processes of one block race by milliseconds (the log of
/// #286: 25 ms), so the wait is short; past it the held deltas are read in
/// index order without the missing one.
pub const DELTA_GAP: Duration = Duration::from_millis(400);

/// A code block as one text (#295): its marked announcement, each marked
/// line on a line of its own, then its end. One text keeps the block one
/// item, so step mode and Up move inside it; the reader makes each marked
/// line its own chunk. A block with no spoken line is its announcement.
fn code_block(summary: &str, lines: &[String], end: &str) -> String {
    if lines.is_empty() {
        return summary.to_string();
    }
    let mut t = format!("{CODE_START}{summary}");
    for l in lines {
        t.push('\n');
        t.push(CODE_LINE);
        t.push_str(l);
    }
    t.push('\n');
    t.push_str(end);
    t
}

/// The deltas of a block in index order (#286). Each `stream` comes from
/// its own hook process, so a block's deltas can reach the runtime out of
/// order (0, 2, 1). A delta whose index is the next one goes on at once,
/// with the held deltas it unblocks; one ahead of a missing index is held.
/// Held deltas are released in index order, the missing ones skipped, when
/// the gap timer fires (`DELTA_GAP`), the turn ends, a decision or a tool
/// announcement releases the prose, or the next block starts (index 0
/// again). A delta behind the expected index (a duplicate), or one whose
/// gap was given up (it came late after all), goes on at once: nothing is
/// dropped for its order, it is read late at worst. A given-up index is
/// forgotten once the next block starts (index 0), so the next block's
/// own delta with that index keeps its place. Deltas after the turn end
/// (#14: the Stop hook races the last ones) are ordered the same way. A
/// new turn, an answer, a stop or a flush drop what is held with the rest
/// of the held prose.
#[derive(Default)]
struct DeltaOrder {
    /// The index the block expects next (0: a new block).
    next: u32,
    /// Deltas that arrived ahead of a missing one: index -> (text, final).
    ahead: BTreeMap<u32, (String, bool)>,
    /// Set from the rules' counter when a gap begins and moved whenever
    /// the held deltas go, so an older gap timer is a no-op (also one of
    /// a closed channel, whose new state starts over).
    gen: u64,
    /// The indices given up when held deltas went without them.
    skipped: BTreeSet<u32>,
}

/// The most missing indices of a block remembered as given up.
const MISSING_MAX: usize = 64;

/// A delta ready for the assembler: (text, index, final).
type Delta = (String, u32, bool);

impl DeltaOrder {
    /// Take one delta. Returns the deltas ready now, in order, and whether
    /// a new gap began (the caller arms its timer and sets `gen`).
    fn accept(&mut self, delta: &str, index: u32, fin: bool) -> (Vec<Delta>, bool) {
        let mut ready = Vec::new();
        if index == 0 && self.next > 0 {
            // The next block (or a sender that does not number its deltas):
            // the old block's held deltas go first.
            ready.extend(self.release());
            self.next = 0;
        }
        if index == 0 {
            // A block starts: the indices the last one gave up are no
            // longer late ones (one that comes now is read as this block's).
            self.skipped.clear();
        }
        let late = index != self.next && self.skipped.remove(&index);
        if index < self.next || self.ahead.contains_key(&index) || late {
            // Behind the gap, or a second delta with a held index: at once,
            // after what is held (never dropped).
            ready.extend(self.release());
            ready.push((delta.to_string(), index, fin));
            return (ready, false);
        }
        if index > self.next {
            let gap = self.ahead.is_empty();
            self.ahead.insert(index, (delta.to_string(), fin));
            return (ready, gap);
        }
        self.skipped.remove(&index);
        ready.push((delta.to_string(), index, fin));
        self.advance(index, fin);
        while let Some((t, f)) = self.ahead.remove(&self.next) {
            let i = self.next;
            ready.push((t, i, f));
            self.advance(i, f);
        }
        if self.ahead.is_empty() {
            self.gen += 1;
        }
        (ready, false)
    }

    fn advance(&mut self, index: u32, fin: bool) {
        self.next = if fin { 0 } else { index.saturating_add(1) };
    }

    /// Everything held, in index order (the missing ones skipped).
    fn release(&mut self) -> Vec<Delta> {
        self.skipped.extend(self.missing().0);
        let held = std::mem::take(&mut self.ahead);
        let mut out = Vec::with_capacity(held.len());
        for (i, (t, f)) in held {
            self.advance(i, f);
            out.push((t, i, f));
        }
        if !out.is_empty() {
            self.gen += 1;
        }
        out
    }

    /// The missing indices below the highest held one, at most
    /// `MISSING_MAX` of them (a sender may number its deltas sparsely),
    /// and how many there are.
    fn missing(&self) -> (Vec<u32>, usize) {
        let top = self.ahead.keys().next_back().copied().unwrap_or(0);
        let first = (self.next..top)
            .filter(|i| !self.ahead.contains_key(i))
            .take(MISSING_MAX)
            .collect();
        // Every held delta but the highest lies in between.
        let held = self.ahead.len().saturating_sub(1);
        let total = (top.saturating_sub(self.next) as usize).saturating_sub(held);
        (first, total)
    }

    /// `missing` for a note.
    fn missing_text(&self) -> String {
        match self.missing() {
            (first, total) if total > first.len() => {
                format!("{first:?} and more ({total} in all)")
            }
            (first, _) => format!("{first:?}"),
        }
    }
}

/// One summarizer call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub token: u64,
    pub channel: String,
    /// The channel's cancel generation at dispatch.
    pub gen: u64,
    pub text: String,
    /// What is read when the call fails: `text` without the code that
    /// verbosity `skip_code` leaves out.
    pub raw: String,
    /// A lead-in before decisions (dropped when the model has nothing to
    /// say about it).
    pub leadin: bool,
    /// Its slot in the reorder buffer (turn-end summaries only).
    pub seq: Option<u64>,
}

/// Something the rules did not speak now, and why (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub channel: Option<String>,
    /// `prose`, `code`, `question`, `permission`, `plan`, `tool`,
    /// `summary` or `earcon`.
    pub kind: &'static str,
    /// What happened and why (`not spoken: mute level 1`).
    pub what: String,
    /// The text concerned, if any.
    pub text: Option<String>,
}

/// A tool that started less than this (seconds) after a decision or a
/// `turn_end` still counts as one from before it (`Rules::late_tool`): a
/// tool's hook process and the next one's start in any order, and no agent
/// goes on with a new tool that soon after an answer.
const TOOL_SLACK: f64 = 1.0;

/// The message came from an earlier turn and was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stale;

/// An `ask`.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub kind: AskKind,
    pub text: String,
    pub options: Vec<Choice>,
    /// A question that takes several options.
    pub multi: bool,
    /// Always spoken after the decision (how to answer this one).
    pub notes: Option<String>,
    /// Spoken after the notes at verbosity `everything`.
    pub hint: Option<String>,
    /// Spoken after the hint the first time a channel gets one.
    pub hint_once: Option<String>,
    /// A question of a set (#283): its index and the set's size. Of a set
    /// of two or more, only the first is spoken (with "Question 1 of N.");
    /// the others are kept for the question navigation.
    pub set: Option<(usize, usize)>,
    /// Its lead-in comes after it (#360): the hook did not find it in the
    /// transcript yet and sends it later. The question waits for it, at
    /// most `LEAD_IN_WAIT`.
    pub lead_in_pending: bool,
    /// The id that ties the late lead-in to this question (the hook: the
    /// tool use's id): a late lead-in with another id is dropped.
    pub lead_in_id: Option<String>,
    /// The tool use that asked it (the hook: `AskUserQuestion`'s id): the
    /// same question of the same tool use again in the turn is dropped.
    pub tool_use_id: Option<String>,
    /// A permission that is not the prompt of the question that waits (#11):
    /// it is read, and the question goes on waiting.
    pub standalone: bool,
    /// The sender's start time: a tool that started before it is not its
    /// answer (`Rules::late_tool`).
    pub t: Option<f64>,
}

impl Ask {
    pub fn new(kind: AskKind, text: &str) -> Ask {
        Ask {
            kind,
            text: text.to_string(),
            options: Vec::new(),
            multi: false,
            notes: None,
            hint: None,
            hint_once: None,
            set: None,
            lead_in_pending: false,
            lead_in_id: None,
            tool_use_id: None,
            standalone: false,
            t: None,
        }
    }

    /// What makes it the same question again: its tool use and its place
    /// in the set. `None` without a tool use id.
    fn key(&self) -> Option<(String, usize)> {
        let id = self.tool_use_id.as_deref().filter(|id| !id.is_empty())?;
        Some((id.to_string(), self.set.map_or(0, |(i, _)| i)))
    }
}

/// A step of the question navigation (#283).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Next,
    Previous,
}

/// Where the question navigation lands (#283): the L2 entry showing the
/// set's current question, its new text, the question (0-based) and the
/// set's size. `edge`: Next on the last question, nothing moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nav {
    pub entry: u64,
    pub text: String,
    pub index: usize,
    pub size: usize,
    pub edge: bool,
}

/// A question set (#283, module docs): the questions' spoken bodies by
/// index, the extras the first one carries, the question shown now and the
/// L2 entry that shows it (bound by the driver once it was spoken).
struct QuestionSet {
    size: usize,
    bodies: Vec<Option<String>>,
    /// The questions as Claude wrote them, to match the screen (#323).
    texts: Vec<Option<String>>,
    /// The review screen was announced (#323).
    reviewed: bool,
    notes: Option<String>,
    hint: Option<String>,
    hint_once: Option<String>,
    current: usize,
    entry: Option<u64>,
    /// A question of it was read aloud (not only stored while muted): until
    /// then the navigation starts at question 1.
    heard: bool,
}

/// A question set read in order (#320): the questions' texts and the L2
/// entries that speak them, bound in order (#323).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadSet {
    size: usize,
    texts: Vec<Option<String>>,
    entries: Vec<Option<u64>>,
    /// The question on screen (`size`: the review, no question).
    current: usize,
    reviewed: bool,
    /// A host reports the screen for it (a `question_shown` came, #323,
    /// owner 2026-10-16): only the question on screen is read, the others
    /// are set aside in L2.
    following: bool,
}

/// What the terminal shows of a question set (#323): a question's text,
/// its place in the set too, or the review screen after the last question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown<'a> {
    Text(&'a str),
    /// Question `index` (0-based) of `size`: in a set of that size the
    /// number tells the question, not `text` (a part of it, or nothing).
    Numbered {
        index: usize,
        size: usize,
        text: &'a str,
    },
    Review,
}

/// What a question shown on screen asks of the driver (#323).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShownMove {
    /// A stepping set moved to this question: read its entry, revised.
    Land(Nav),
    /// A set read in order: read this question's entry, alone (the
    /// others are set aside, `read_set_aside`).
    Entry {
        entry: u64,
        index: usize,
        size: usize,
    },
    /// The review screen: say so, once.
    Review,
}

/// Text folded for matching the screen: lower case, letters and digits
/// only, no separators (the terminal cuts a word wider than a line in
/// two, and the screen's lines are joined with a space).
/// `read_mode` `final`: a reply under this many words is read after the
/// text before it when that has `LONG_BEFORE` words or more (#355: on the
/// owner's sessions this caught most of the reports a short closing line
/// would have hidden, and never fired on a turn that was fine).
pub const SHORT_REPLY: usize = 40;
pub const LONG_BEFORE: usize = 60;

fn fold(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// A question's lead-in and the turn's text are matched by containment
/// once folded (module docs, "Lead-in once"): a folded text shorter than
/// this matches only a whole block or a whole part of the lead-in, so a
/// short "OK." is never taken for a part of a longer text by chance.
const ECHO_MIN: usize = 20;

/// `text` marked as spoken form already (the text rules ran on it), so the
/// reader only cuts it into sentences (#294). Empty text stays empty.
fn as_spoken(text: &str) -> String {
    match text.trim() {
        "" => String::new(),
        t => format!("{SPOKEN}{t}"),
    }
}

/// The parts of a lead-in: the hook joins the text blocks of the
/// question's message with a blank line (`sonara-hook` `transcript.rs`).
fn paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A part of a lead-in (folded) was read already: it is one of the
/// turn's blocks `said`, or (from `ECHO_MIN` characters) inside them.
fn read_already(said: &[String], all: &str, part: &str) -> bool {
    said.iter().any(|s| s == part) || (part.len() >= ECHO_MIN && all.contains(part))
}

/// A part of a lead-in (folded) starts with one of the turn's blocks
/// `said` (the first deltas of a block whose last ones come after the
/// lead-in, #286): the length in folded characters of the longest such
/// block. A block shorter than `ECHO_MIN` counts only when it is the last
/// one taken and still `open`.
fn said_prefix(said: &[String], open: bool, part: &str) -> Option<usize> {
    let last = said.len().checked_sub(1).filter(|_| open);
    said.iter()
        .enumerate()
        .filter(|(i, s)| {
            !s.is_empty()
                && s.len() < part.len()
                && part.starts_with(s.as_str())
                && (s.len() >= ECHO_MIN || Some(*i) == last)
        })
        .map(|(_, s)| s.chars().count())
        .max()
}

/// The raw `text` after its first `n` folded characters.
fn tail_after(text: &str, n: usize) -> &str {
    let mut count = 0;
    let mut cut = text.len();
    for (i, c) in text.char_indices() {
        if count >= n {
            cut = i;
            break;
        }
        count += c.to_lowercase().filter(|c| c.is_alphanumeric()).count();
    }
    &text[cut..]
}

/// `tail_after` without the spaces and sentence marks that start it.
fn rest_after(text: &str, n: usize) -> &str {
    tail_after(text, n).trim_start_matches(|c: char| c.is_whitespace() || ".,;:!?".contains(c))
}

/// What is left of `reply` once the blocks `fresh` (folded) were read:
/// empty when all of it was, `None` when they are not its beginning. With
/// whether it goes on in the last of them (`open`: that one has not
/// ended), whose last sentence can be cut anywhere, also inside a word.
/// `raw`: that last block as it came, for an exact cut (`fold` keeps no
/// markup, such as the end of a code block).
fn left_of(reply: &str, fresh: &[String], raw: &str, open: bool) -> Option<(String, bool)> {
    let folded = fold(reply);
    let all = fresh.concat();
    if all.is_empty() || folded.is_empty() {
        return None;
    }
    if all.ends_with(&folded) || (folded.len() >= ECHO_MIN && all.contains(&folded)) {
        return Some((String::new(), false));
    }
    let raw = raw.trim_start();
    if let Some(rest) = reply.strip_prefix(raw).filter(|_| open && !raw.is_empty()) {
        return Some((rest.to_string(), true));
    }
    // Its first blocks, after late text of the last reply maybe.
    (0..fresh.len())
        .map(|i| fresh[i..].concat())
        .find(|s| !s.is_empty() && folded.starts_with(s.as_str()))
        .map(|s| {
            let n = s.chars().count();
            let (tail, rest) = (tail_after(reply, n), rest_after(reply, n));
            if open && !rest.is_empty() && tail.trim_start() == rest {
                (tail.to_string(), true)
            } else {
                (rest.to_string(), false)
            }
        })
}

/// A lead-in the lead-in path read, folded: whole and by part.
#[derive(Debug, Clone, Default)]
struct LeadText {
    whole: String,
    parts: Vec<String>,
}

impl LeadText {
    fn new(text: &str) -> LeadText {
        LeadText {
            whole: fold(text),
            parts: paragraphs(text).iter().map(|p| fold(p)).collect(),
        }
    }
}

/// The block so far (folded) may still turn out to be one of the lead-ins.
fn may_echo(leads: &[LeadText], block: &str) -> bool {
    leads.iter().any(|l| l.whole.contains(block))
}

/// The block (folded) repeats one of the lead-ins: inside it from
/// `ECHO_MIN` characters, else equal to it or to one of its parts.
fn echoes(leads: &[LeadText], block: &str) -> bool {
    !block.is_empty()
        && leads.iter().any(|l| {
            l.whole.contains(block)
                && (block.len() >= ECHO_MIN
                    || l.whole == block
                    || l.parts.iter().any(|p| p == block))
        })
}

/// The `MessageDisplay` copy of a lead-in (module docs, "Lead-in once"):
/// the deltas of the block being streamed, held while the block's text so
/// far is inside a lead-in already read. The block is judged when it ends
/// (its `final`, the next block) or at a release point (a decision, a
/// tool, the turn end): a repeat is dropped, anything else is replayed in
/// order, so nothing of a block that only starts like the lead-in is lost.
#[derive(Debug, Default)]
struct Echo {
    /// The block's text so far, folded.
    block: String,
    /// Its deltas held until it is judged.
    held: Vec<Delta>,
    /// Not a repeat: its deltas go on.
    passing: bool,
    /// Judged a repeat at a release point: its deltas that still fit the
    /// lead-in are dropped too.
    dropped: bool,
}

/// The block streamed after a turn end in which the reply was read
/// (`Turn::replied`): its deltas are dropped while they repeat that reply,
/// and go on in full once one does not (a woken reply can begin with the
/// same words).
#[derive(Debug, Default)]
struct ReplyEcho {
    /// Its deltas dropped so far, by index.
    dropped: BTreeMap<u32, (String, bool)>,
    /// Not a repeat: its deltas go on.
    passing: bool,
}

impl ReplyEcho {
    /// Index 0 came. A dropped delta that came ahead of it (#286) is of
    /// its block, unless a dropped block began or ended before.
    fn begin(&mut self) {
        self.passing = false;
        if self.dropped.contains_key(&0) || self.dropped.values().any(|(_, fin)| *fin) {
            self.dropped.clear();
        }
    }

    /// The block from its first delta up to `index`, folded, when every
    /// delta before `index` was dropped here.
    fn so_far(&self, delta: &str, index: u32) -> Option<String> {
        let before = || self.dropped.range(..index);
        (before().count() == index as usize).then(|| {
            let mut s: String = before().map(|(_, (t, _))| fold(t)).collect();
            s.push_str(&fold(delta));
            s
        })
    }
}

/// Which of `texts` the screen's `shown` is: equal once folded, else the
/// one starting with it (a cut-off screen, at least 20 characters).
fn match_text(texts: &[Option<String>], shown: &str) -> Option<usize> {
    let s = fold(shown);
    if s.is_empty() {
        return None;
    }
    let folded: Vec<Option<String>> = texts.iter().map(|t| t.as_deref().map(fold)).collect();
    folded
        .iter()
        .position(|t| t.as_deref() == Some(s.as_str()))
        .or_else(|| {
            (s.len() >= 20).then(|| {
                folded
                    .iter()
                    .position(|t| t.as_deref().is_some_and(|t| t.starts_with(&s)))
            })?
        })
}

/// Which question of the set `texts` the screen shows.
fn find_shown(texts: &[Option<String>], shown: Shown) -> Option<usize> {
    match shown {
        Shown::Numbered { index, size, .. } if size == texts.len() => {
            texts.get(index)?.as_ref().map(|_| index)
        }
        Shown::Numbered { text, .. } | Shown::Text(text) => match_text(texts, text),
        Shown::Review => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Decision {
    id: u64,
    text: String,
    kind: &'static str,
}

/// A summary (or raw text) waiting for its turn to be spoken.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    channel: String,
    gen: u64,
    /// The raw text, read unless there is a summary.
    text: String,
    leadin: bool,
    digest: Digest,
}

/// What came of a turn's prose.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Digest {
    /// Too short for a summary: read as it is.
    Short,
    Summary(String),
    /// The model had nothing to say (the SKIP answer).
    Skip,
    /// The call failed, timed out or came back empty.
    Failed,
}

/// One channel's turn state.
struct Turn {
    assembler: ProseAssembler,
    /// Start time of the last turn_start.
    t: Option<f64>,
    /// Start time of the last decision or `turn_end` (`late_tool`).
    settled_t: Option<f64>,
    current: Option<String>,
    retired: VecDeque<String>,
    /// A question is unanswered (suppresses its permission prompt).
    awaiting: bool,
    /// `hint_once` was spoken in this channel.
    hinted: bool,
    /// The question set waiting for its answer (#283).
    questions: Option<QuestionSet>,
    /// A question set read in order (`question_step` off, #320): each
    /// question its own entry, for the screen follower (#323).
    read_set: Option<ReadSet>,
    /// The lead-ins of the turn's questions the lead-in path read (#323):
    /// the same text from `MessageDisplay` later in the turn is not read
    /// again (`echo`). Kept until the turn ends.
    lead_in: Vec<LeadText>,
    /// A lead-in came for the question asked next (`read_mode` `final`: a
    /// question without one drops the text before it).
    lead_in_taken: bool,
    /// The `MessageDisplay` block that may repeat a lead-in (`Echo`).
    echo: Echo,
    /// The turn's text blocks taken for reading, raw text folded, one entry
    /// per block (a block's deltas appended in index order): spoken, or held
    /// to be spoken. A question's lead-in drops the parts found here.
    said: Vec<String>,
    /// How many of `said` were spoken (nothing held after them): dropping
    /// the held prose forgets the entries after it, never spoken.
    said_mark: usize,
    /// The last of `said` is a block still open (its last delta was not
    /// final).
    said_open: bool,
    /// The questions applied this turn, by tool use and place in the set:
    /// the same one again is dropped.
    asked: Vec<(String, usize)>,
    /// Decisions wait in `pending` for a late lead-in (#360).
    lead_in_wait: Option<LeadInWait>,
    /// The final reply the hook sent with `Stop` (`read_mode` `final`),
    /// and the text before it.
    reply: Option<(String, Option<String>)>,
    /// The reply read at the turn end, folded: its blocks that come after
    /// are not read again.
    replied: Option<String>,
    /// The block after the turn end that may be one of `replied`'s.
    reply_echo: ReplyEcho,
    /// The reply the last `turn_end` named, folded, in every read mode.
    last_reply: Option<String>,
    /// How many of `said` there were at the last `turn_end`: those after
    /// it are late text or a woken reply (#343).
    said_end: usize,
    /// The last block of those as it came.
    said_raw: String,
    /// The text taken between the last `turn_end` and the flush, folded:
    /// a reply with it is the one the user flushed.
    flushed: String,
    /// Prose held by `read_mode`, each chunk with whether it starts a
    /// paragraph (joined with a blank line in whole messages).
    held_prose: Vec<(String, bool)>,
    /// The next chunk starts a paragraph (a blank line or a block ended).
    new_para: bool,
    /// The index of the last delta (its number within its block).
    last_index: Option<u32>,
    /// The block's deltas in index order (#286).
    order: DeltaOrder,
    /// The turn released its prose (turn_end, or a tool in read mode
    /// `queue`): no more holding.
    released: bool,
    /// The turn ended (`turn_end`): its messages are ready. A channel
    /// whose turn_end has not come is still writing (flush scope `all`
    /// keeps it, #228).
    ended: bool,
    /// The driver already ended the channel's batch for a new turn that
    /// came without a `turn_start` (`take_new_turn`, #243).
    batch_cut: bool,
    /// The user flushed this reply (#228): the rest of it is skipped until
    /// the next `turn_start` (or a new turn without one, `take_new_turn`),
    /// except its decisions.
    skip_reply: bool,
    /// This turn's prose chunks, each with whether it is read as it is
    /// (false: code that `skip_code` leaves out, for the summarizer only),
    /// and how many were voiced by a summary.
    prose: Vec<(String, bool)>,
    voiced: usize,
    /// How many of `prose` `read_mode` `final` keeps for a summary when it
    /// drops the text between tools: a finished reply, a lead-in.
    keep: usize,
    /// Cancel generation: moved by a new turn, an answer or a stop, so a
    /// summary dispatched before is dropped when it lands (#13). Unique
    /// over all channels, so a closed and reopened channel never matches.
    gen: u64,
    settle_gen: u64,
    settle_armed: bool,
    /// Decisions waiting for the settle window (summary mode, #16).
    pending: Vec<Decision>,
    /// Decisions held behind a summary in flight: (owner token, items).
    held: Option<(u64, Vec<Decision>)>,
    inflight: u32,
    last_token: u64,
}

impl Turn {
    fn new(gen: u64) -> Turn {
        Turn {
            assembler: ProseAssembler::new(),
            t: None,
            settled_t: None,
            current: None,
            retired: VecDeque::new(),
            awaiting: false,
            hinted: false,
            questions: None,
            read_set: None,
            lead_in: Vec::new(),
            lead_in_taken: false,
            echo: Echo::default(),
            said: Vec::new(),
            said_mark: 0,
            said_open: false,
            asked: Vec::new(),
            lead_in_wait: None,
            reply: None,
            replied: None,
            reply_echo: ReplyEcho::default(),
            last_reply: None,
            said_end: 0,
            said_raw: String::new(),
            flushed: String::new(),
            held_prose: Vec::new(),
            new_para: false,
            last_index: None,
            order: DeltaOrder::default(),
            released: false,
            ended: false,
            batch_cut: false,
            skip_reply: false,
            prose: Vec::new(),
            voiced: 0,
            keep: 0,
            gen,
            settle_gen: 0,
            settle_armed: false,
            pending: Vec::new(),
            held: None,
            inflight: 0,
            last_token: 0,
        }
    }

    /// The prose kept for a summary and not yet voiced, now voiced as it
    /// is: summaries were turned off before its summary went out (review
    /// 2026-10-16 #13).
    fn take_kept(&mut self) -> Vec<(String, bool)> {
        let kept = self.prose[self.voiced..]
            .iter()
            .filter(|(_, read)| *read)
            .map(|(t, _)| (t.clone(), false))
            .collect();
        self.voiced = self.prose.len();
        kept
    }

    /// The text taken since the last `turn_end`, folded.
    fn after_end(&self) -> String {
        match self.said.get(self.said_end..) {
            Some(fresh) if self.ended => fresh.concat(),
            _ => String::new(),
        }
    }

    /// Forget the text taken but never spoken (`said_mark`).
    fn unsay(&mut self) {
        self.said.truncate(self.said_mark);
        self.said_end = self.said_end.min(self.said.len());
        self.said_raw.clear();
        self.said_open = false;
    }

    /// A decision or `turn_end` of `t` came (`late_tool`): the latest
    /// counts, as hook processes arrive in any order.
    fn settle(&mut self, t: Option<f64>) {
        if let Some(t) = t {
            self.settled_t = Some(self.settled_t.map_or(t, |s| s.max(t)));
        }
    }

    fn stale(&self, turn: Option<&str>, t: Option<f64>) -> bool {
        if let (Some(t), Some(start)) = (t, self.t) {
            if t < start {
                return true;
            }
        }
        turn.is_some_and(|id| self.retired.iter().any(|r| r == id))
    }
}

/// See the module docs.
pub struct Rules {
    pub settings: Settings,
    turns: HashMap<String, Turn>,
    next_gen: u64,
    next_decision: u64,
    next_token: u64,
    /// Send mode `message` (#235, module docs).
    whole: bool,
    /// Reorder buffer (#88): turn-end summaries are heard in dispatch
    /// order, whatever order the summarizer finishes them in.
    next_seq: u64,
    serve_seq: u64,
    parked: BTreeMap<u64, Release>,
    /// What a hung slot speaks when its watchdog fires.
    watched: HashMap<u64, Release>,
    /// Notes since the last `take_notes` (module docs).
    notes: RefCell<Vec<Note>>,
}

impl Rules {
    pub fn new(settings: Settings) -> Rules {
        Rules {
            settings,
            turns: HashMap::new(),
            next_gen: 0,
            next_decision: 0,
            next_token: 0,
            whole: false,
            next_seq: 0,
            serve_seq: 0,
            parked: BTreeMap::new(),
            watched: HashMap::new(),
            notes: RefCell::new(Vec::new()),
        }
    }

    /// Join every release of prose into one `Speak` (#235, module docs):
    /// the current engine takes whole messages.
    pub fn set_whole_messages(&mut self, on: bool) {
        self.whole = on;
    }

    pub fn whole_messages(&self) -> bool {
        self.whole
    }

    /// The notes left since the last call (module docs).
    pub fn take_notes(&self) -> Vec<Note> {
        std::mem::take(&mut *self.notes.borrow_mut())
    }

    fn note(&self, channel: Option<&str>, kind: &'static str, what: String, text: Option<String>) {
        self.notes.borrow_mut().push(Note {
            channel: channel.map(str::to_string),
            kind,
            what,
            text,
        });
    }

    fn gen(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    fn turn(&mut self, channel: &str) -> &mut Turn {
        if !self.turns.contains_key(channel) {
            let gen = self.gen();
            self.turns.insert(channel.to_string(), Turn::new(gen));
        }
        self.turns.get_mut(channel).expect("inserted")
    }

    /// Channels with L3 state.
    pub fn channels(&self) -> Vec<String> {
        let mut v: Vec<String> = self.turns.keys().cloned().collect();
        v.sort();
        v
    }

    /// The channel awaits an answer to a question.
    pub fn awaiting(&self, channel: &str) -> bool {
        self.turns.get(channel).is_some_and(|t| t.awaiting)
    }

    /// `ask` would drop it as the same question again (its tool use and
    /// place in the set were applied this turn): it starts no new turn.
    pub fn repeated_ask(&self, channel: &str, ask: &Ask) -> bool {
        ask.key().is_some_and(|k| {
            self.turns
                .get(channel)
                .is_some_and(|c| c.asked.contains(&k))
        })
    }

    fn summaries(&self) -> bool {
        self.settings.summaries.enabled
    }

    fn earcon(&self, out: &mut Vec<Action>, e: Earcon) {
        if self.settings.mute_level < 2 {
            out.push(Action::Earcon(e));
        } else {
            self.note(
                None,
                "earcon",
                format!("{} not played: mute level 2", e.as_str()),
                None,
            );
        }
    }

    fn speak(
        &self,
        out: &mut Vec<Action>,
        channel: &str,
        text: String,
        decision: bool,
        kind: &'static str,
    ) {
        self.say(out, channel, text, decision, false, kind);
    }

    fn say(
        &self,
        out: &mut Vec<Action>,
        channel: &str,
        text: String,
        decision: bool,
        release: bool,
        kind: &'static str,
    ) {
        if text.trim().is_empty() {
            return;
        }
        if self.settings.mute_level == 0 {
            out.push(Action::Speak {
                channel: channel.to_string(),
                text,
                decision,
                release,
                kind,
            });
        } else {
            // Kept as the session's latest message, not read (#243).
            out.push(Action::Store {
                channel: channel.to_string(),
                text,
                decision,
                kind,
            });
        }
    }

    /// Drop the prose held by `read_mode`, noted for the troubleshooting
    /// log: in `done` that can be a whole turn.
    /// The deltas held for their order (#286) go with it: the block goes
    /// on past them.
    fn drop_held(&mut self, channel: &str, why: &str) -> usize {
        let c = self.turn(channel);
        let n = std::mem::take(&mut c.held_prose).len();
        let deltas = c.order.release().len();
        let echo = std::mem::take(&mut c.echo).held.len();
        if n > 0 {
            // Never spoken: a lead-in with the same text is read.
            c.unsay();
        }
        if echo > 0 {
            self.note(
                Some(channel),
                "prose",
                format!("dropped: {echo} delta(s) held as a possible repeat of a lead-in ({why})"),
                None,
            );
        }
        if n > 0 {
            let mode = self.settings.read_mode.as_str();
            self.note(
                Some(channel),
                "prose",
                format!("dropped: {n} held chunk(s) ({why}, read_mode {mode})"),
                None,
            );
        }
        if deltas > 0 {
            self.note(
                Some(channel),
                "prose",
                format!("dropped: {deltas} delta(s) held for their order ({why}, #286)"),
                None,
            );
        }
        n + deltas
    }

    /// `read_mode` `final`: drop the text between tools, the held prose and
    /// what is kept of it for a summary.
    fn drop_chatter(&mut self, channel: &str, why: &str) {
        self.drop_held(channel, why);
        let c = self.turn(channel);
        let keep = c.keep.max(c.voiced);
        let n = c.prose.len().saturating_sub(keep);
        c.prose.truncate(keep);
        if n > 0 {
            self.note(
                Some(channel),
                "prose",
                format!("dropped: {n} chunk(s) kept for the summary ({why}, read_mode final)"),
                None,
            );
        }
    }

    /// Summaries are off: the prose kept for a summary while they were on
    /// goes before the held prose, read as it is (review 2026-10-16 #13).
    /// Returns how many chunks it moved.
    fn hold_kept(&mut self, channel: &str) -> usize {
        let c = self.turn(channel);
        let kept = c.take_kept();
        let n = kept.len();
        c.held_prose.splice(0..0, kept);
        self.note_kept(channel, n);
        n
    }

    fn note_kept(&self, channel: &str, n: usize) {
        if n > 0 {
            self.note(
                Some(channel),
                "prose",
                format!("read as it is: {n} chunk(s) kept for the summary (summaries turned off)"),
                None,
            );
        }
    }

    /// Speak the prose held by `read_mode`.
    fn flush_prose(&mut self, out: &mut Vec<Action>, channel: &str) {
        let n = self.turn(channel).held_prose.len();
        self.flush_prose_upto(out, channel, n);
    }

    /// Speak the first `n` chunks of the held prose (`speak_chunks`).
    fn flush_prose_upto(&mut self, out: &mut Vec<Action>, channel: &str, n: usize) {
        let c = self.turn(channel);
        let n = n.min(c.held_prose.len());
        let held: Vec<(String, bool)> = c.held_prose.drain(..n).collect();
        if held.is_empty() {
            return;
        }
        if c.held_prose.is_empty() {
            // Spoken up to here (a flush of nothing moves nothing).
            c.said_mark = c.said.len();
        }
        self.speak_chunks(out, channel, held);
    }

    /// Speak chunks of prose, each with whether it starts a paragraph: one
    /// `Speak` in whole messages (module docs), else one per chunk.
    fn speak_chunks(&self, out: &mut Vec<Action>, channel: &str, held: Vec<(String, bool)>) {
        // The prose is in its spoken form already (the text rules ran in
        // the assembler).
        if !self.whole {
            for (text, _) in held {
                self.speak(out, channel, as_spoken(&text), false, "prose");
            }
            return;
        }
        let mut text = String::new();
        for (t, para) in held {
            if !text.is_empty() {
                text.push_str(if para { "\n\n" } else { " " });
            }
            text.push_str(&t);
        }
        self.speak(out, channel, as_spoken(&text), false, "prose");
    }

    // -- messages ---------------------------------------------------------

    /// The lead-in of a question from the hook (#323, `stream` with
    /// `lead_in`): read as prose, once (module docs, "Lead-in once"): its
    /// parts the turn read already are dropped, and the same text from
    /// `MessageDisplay` later in the turn is dropped too.
    pub fn lead_in(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        self.take_lead_in(channel, turn, delta, None, t)
    }

    /// A question's lead-in that comes after it (#360, `stream` with
    /// `lead_in` and `lead_in_id`): read first only while the question with
    /// that id waits, then the question goes; an empty one reads nothing
    /// and lets it go. Any other (its question answered, read already, or
    /// another one) is dropped. Its parts the turn read already are not
    /// read again, as for `lead_in`.
    pub fn late_lead_in(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        id: &str,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        self.take_lead_in(channel, turn, delta, Some(id), t)
    }

    fn take_lead_in(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        id: Option<&str>,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        if self.turns.get(channel).is_some_and(|c| c.stale(turn, t)) {
            return Err(Stale);
        }
        let waiting = self
            .turns
            .get(channel)
            .and_then(|c| c.lead_in_wait.as_ref())
            .is_some_and(|w| id.is_none() || w.id.as_deref() == id);
        if id.is_some() && !waiting {
            self.note(
                Some(channel),
                "prose",
                "dropped: a late lead-in whose question is not waiting (#360)".into(),
                Some(delta.to_string()),
            );
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        if !delta.trim().is_empty() {
            // The last block taken, maybe still open: its later deltas are
            // checked against this lead-in (`Echo`).
            let open = self
                .turns
                .get(channel)
                .and_then(|c| c.said.last().cloned())
                .filter(|s| !s.is_empty());
            if self.settings.read_mode == ReadMode::Final {
                // First: the held text was never spoken, so the lead-in
                // that repeats it is read in its place. So is the end of
                // the open block the assembler holds.
                self.drop_chatter(channel, "text before the question");
                let c = self.turn(channel);
                c.assembler = ProseAssembler::new();
                // Nothing after the last flush was spoken, held prose or
                // not (the end of the block was in the assembler).
                c.unsay();
            }
            match self.unread(channel, delta) {
                None => {
                    self.note(
                        Some(channel),
                        "prose",
                        "dropped: the question's lead-in was read already".into(),
                        Some(delta.to_string()),
                    );
                    // The lead-in still ends the open block: the sentence
                    // the assembler holds until whitespace or the block's
                    // end comes is read now, before the question.
                    out = self.stream_as(channel, turn, "", 0, true, t, true)?;
                }
                Some(text) => {
                    if text != delta {
                        self.note(
                            Some(channel),
                            "prose",
                            "read in part: the rest of the question's lead-in was read already"
                                .into(),
                            Some(text.clone()),
                        );
                    }
                    // It belongs to its question: read even in a flushed
                    // reply, whose other text stays skipped (Spectra,
                    // 2026-10-26).
                    let c = self.turn(channel);
                    let skip = std::mem::take(&mut c.skip_reply);
                    if skip {
                        // The end of the skipped block it holds stays unread.
                        c.assembler = ProseAssembler::new();
                    }
                    let streamed = self.stream_as(channel, turn, &text, 0, true, t, true);
                    self.turn(channel).skip_reply = skip;
                    out = streamed?;
                    let c = self.turn(channel);
                    c.keep = c.prose.len();
                    // The whole lead-in, its parts read before included:
                    // a block that repeats it later is dropped.
                    let c = self.turn(channel);
                    c.lead_in.push(LeadText::new(delta));
                    // The open block's later deltas (#286) count with its
                    // first ones.
                    if let Some(open) = open.filter(|o| may_echo(&c.lead_in, o)) {
                        c.echo.block = open;
                    }
                }
            }
        }
        if id.is_none() && !delta.trim().is_empty() {
            // Its question comes next (a late one was asked already).
            self.turn(channel).lead_in_taken = true;
        }
        if waiting {
            self.release_lead_in_wait(&mut out, channel);
        }
        Ok(out)
    }

    /// The parts of the lead-in `delta` the turn has not read (`said`),
    /// joined with a blank line; `delta` itself when it read none of them,
    /// `None` when it read them all. A part that starts with a block the
    /// turn read (`said_prefix`) keeps only the rest. A part without
    /// letters or digits goes with the rest: dropped only when every other
    /// part was read.
    fn unread(&self, channel: &str, delta: &str) -> Option<String> {
        let said: &[String] = self.turns.get(channel).map_or(&[], |c| &c.said);
        let open = self.turns.get(channel).is_some_and(|c| c.said_open);
        let all = said.concat();
        let parts = paragraphs(delta);
        // Per part: `None` without letters or digits, else what to read
        // (`None`: read already).
        let left: Vec<Option<Option<&str>>> = parts
            .iter()
            .map(|p| {
                let f = fold(p);
                if f.is_empty() {
                    None
                } else if read_already(said, &all, &f) {
                    Some(None)
                } else {
                    Some(Some(
                        said_prefix(said, open, &f).map_or(p.as_str(), |n| rest_after(p, n)),
                    ))
                }
            })
            .collect();
        if !left.iter().any(|l| matches!(l, Some(Some(_)))) {
            return None;
        }
        let whole = parts
            .iter()
            .zip(&left)
            .all(|(p, l)| l.is_none_or(|t| t == Some(p.as_str())));
        if whole {
            return Some(delta.to_string());
        }
        let kept: Vec<&str> = parts
            .iter()
            .zip(&left)
            .filter_map(|(p, l)| match l {
                None => Some(p.as_str()),
                Some(t) => *t,
            })
            .collect();
        Some(kept.join("\n\n"))
    }

    /// The decisions that waited for a late lead-in go, in order (#360).
    /// With summaries on they go through the settle window, now that the
    /// lead-in is there to summarize.
    fn release_lead_in_wait(&mut self, out: &mut Vec<Action>, channel: &str) {
        self.turn(channel).lead_in_wait = None;
        if self.summaries() {
            self.arm_settle(out, channel);
            return;
        }
        let items = std::mem::take(&mut self.turn(channel).pending);
        for item in items {
            self.enqueue_or_hold(out, channel, item, false);
        }
    }

    /// Start waiting for the late lead-in of `ask` (#360), unless a
    /// question of the channel waits already.
    fn wait_lead_in(&mut self, out: &mut Vec<Action>, channel: &str, ask: &Ask) {
        if self.turn(channel).lead_in_wait.is_some() {
            return;
        }
        let gen = self.gen();
        self.turn(channel).lead_in_wait = Some(LeadInWait {
            gen,
            id: ask.lead_in_id.clone(),
        });
        out.push(Action::Timer {
            after: LEAD_IN_WAIT,
            timer: Timer::LeadIn {
                channel: channel.to_string(),
                gen,
            },
        });
    }

    /// The final reply of the turn, sent by the hook with `Stop`: the
    /// `turn_end` that follows reads it in `read_mode` `final`, the other
    /// modes ignore it.
    pub fn reply(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        text: &str,
        before: Option<&str>,
        t: Option<f64>,
    ) -> Result<(), Stale> {
        if self.turns.get(channel).is_some_and(|c| c.stale(turn, t)) {
            return Err(Stale);
        }
        let text = text.trim();
        let before = before.map(str::trim).filter(|b| !b.is_empty());
        self.turn(channel).reply =
            (!text.is_empty()).then(|| (text.to_string(), before.map(str::to_string)));
        Ok(())
    }

    /// `read_mode` `final` at the turn end: the held prose (the text
    /// between tools) goes and the reply is assembled in its place. After a
    /// flush, a reply other than the flushed one is a woken turn that wrote
    /// prose only (#343): it is read in every read mode, as a new message.
    fn take_reply(&mut self, channel: &str) -> Vec<Action> {
        let final_mode = self.settings.read_mode == ReadMode::Final;
        let c = self.turn(channel);
        let Some((reply, mut before)) = c.reply.take() else {
            return Vec::new();
        };
        let folded = fold(&reply);
        let last = c.last_reply.replace(folded.clone()).unwrap_or_default();
        let cut = std::mem::take(&mut c.flushed);
        let mut out = Vec::new();
        if c.skip_reply {
            // The text cut by the flush is of this reply: not a late piece
            // of the last one, nor a few letters found by chance.
            let flushed = last == folded
                || (!cut.is_empty()
                    && !last.contains(&cut)
                    && (folded.starts_with(&cut)
                        || (cut.len() >= ECHO_MIN && folded.contains(&cut))));
            if !c.ended || flushed {
                return Vec::new();
            }
            c.skip_reply = false;
            out.push(Action::EndBatch {
                channel: channel.to_string(),
            });
        } else if !final_mode {
            // Read as it came. But after a woken reply read here, the next
            // one can be a text found in it, dropped as its repeat.
            let unheard =
                c.ended && c.replied.is_some() && c.said.len() <= c.said_end && last != folded;
            if !unheard {
                return Vec::new();
            }
        }
        if c.ended {
            // No tool ran since the last turn end: the text before a tool
            // is that turn's.
            before = None;
        }
        let words = |s: &str| s.split_whitespace().count();
        let reply = match before {
            Some(b) if words(&reply) < SHORT_REPLY && words(&b) >= LONG_BEFORE => {
                // A short reply after a long report ("the tests are still
                // running"): the report is what the user needs to hear.
                self.note(
                    Some(channel),
                    "prose",
                    format!(
                        "read with the text before it: the reply has under {SHORT_REPLY} \
                         words, the text before it {LONG_BEFORE} or more (read_mode final)"
                    ),
                    None,
                );
                format!("{b}\n\n{reply}")
            }
            _ => reply,
        };
        let c = self.turn(channel);
        // Prose after the turn end was read as it came, or waits for its
        // summary: a woken reply of prose only reads what is left of it.
        // It goes on in the open block, else the assembler ends that one's
        // last sentence at the next index 0.
        let left = c
            .ended
            .then(|| c.said.get(c.said_end..))
            .flatten()
            .and_then(|fresh| left_of(&reply, fresh, &c.said_raw, c.said_open));
        if left.is_none() {
            // The reply restarts the text: the assembler forgets the text
            // between tools.
            self.drop_chatter(channel, "text between tools");
        }
        let c = self.turn(channel);
        if left.is_none() {
            c.assembler = ProseAssembler::new();
            c.new_para = false;
        }
        c.last_index = None;
        c.order.next = 0;
        c.order.skipped.clear();
        c.replied = Some(fold(&reply));
        c.reply_echo = ReplyEcho::default();
        c.released = true;
        let (text, goes_on) = left.unwrap_or((reply, false));
        // Past every index the open block can have had.
        let index = if goes_on { u32::MAX } else { 0 };
        out.extend(self.assemble(channel, vec![(text, index, true)]));
        let c = self.turn(channel);
        c.assembler = ProseAssembler::new();
        c.last_index = None;
        out
    }

    /// A delta of streamed prose (`index` numbers the deltas of a block,
    /// restarting at 0 for a new block; `final` ends the block). A block
    /// that repeats a question's lead-in read already is dropped (`Echo`).
    pub fn stream(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        index: u32,
        is_final: bool,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        self.stream_as(channel, turn, delta, index, is_final, t, false)
    }

    /// `stream`; `lead`: the delta is a question's lead-in (one whole
    /// block), never taken for a repeat of one.
    #[allow(clippy::too_many_arguments)]
    fn stream_as(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        index: u32,
        is_final: bool,
        t: Option<f64>,
        lead: bool,
    ) -> Result<Vec<Action>, Stale> {
        if self.turns.get(channel).is_some_and(|c| c.stale(turn, t)) {
            return Err(Stale);
        }
        let mut out = Vec::new();
        let c = self.turn(channel);
        // Index 0 of a block whose later deltas are known to be no repeat
        // and wait for it (#286).
        let awaited = index == 0
            && !lead
            && c.reply_echo.passing
            && c.order.next == 0
            && !c.order.ahead.is_empty();
        if awaited {
            c.reply_echo.passing = false;
        } else if index == 0 && !lead {
            c.reply_echo.begin();
        }
        if let Some(replied) = c.replied.as_deref().filter(|_| c.ended && !c.skip_reply) {
            let echo = &mut c.reply_echo;
            let repeat = !awaited
                && replied.contains(&fold(delta))
                && (lead
                    || !echo.passing
                        && echo
                            .so_far(delta, index)
                            .is_none_or(|s| replied.contains(&s)));
            if repeat {
                // A block of the reply read at the turn end.
                if !lead {
                    echo.dropped.insert(index, (delta.to_string(), is_final));
                }
                self.note(
                    Some(channel),
                    "prose",
                    "dropped: the final reply again (read_mode final)".into(),
                    Some(delta.to_string()),
                );
                return Ok(out);
            }
            if !lead && !echo.passing {
                // Another reply: its first deltas are read after all.
                echo.passing = true;
                // Those after a missing index 0 wait for it (`begin`).
                if index == 0 || echo.dropped.contains_key(&0) {
                    let dropped = std::mem::take(&mut echo.dropped);
                    if index == 0 {
                        out.extend(self.stream_ordered(channel, delta, 0, is_final, false));
                    }
                    for (i, (d, fin)) in dropped {
                        out.extend(self.stream_ordered(channel, &d, i, fin, false));
                    }
                    if index == 0 {
                        return Ok(out);
                    }
                }
            }
        }
        let c = self.turn(channel);
        if c.skip_reply {
            // The user flushed this reply (#228): the rest is skipped.
            let dropped: Vec<(&'static str, String)> = c
                .assembler
                .feed(delta, index, is_final)
                .into_iter()
                .filter_map(|ch| match ch {
                    Chunk::Text(t) => Some(("prose", t)),
                    Chunk::Code { summary, .. } => Some(("code", summary)),
                    Chunk::ParagraphBreak => None,
                })
                .collect();
            for (kind, t) in dropped {
                self.note(
                    Some(channel),
                    kind,
                    "dropped: flushed reply".into(),
                    Some(t),
                );
            }
            return Ok(out);
        }
        out.extend(self.stream_ordered(channel, delta, index, is_final, lead));
        Ok(out)
    }

    /// `stream_as` for a delta to be read: the block's deltas in index
    /// order (#286, `DeltaOrder`). The next block starting releases what
    /// the last one held, with a note.
    fn stream_ordered(
        &mut self,
        channel: &str,
        delta: &str,
        index: u32,
        is_final: bool,
        lead: bool,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        let c = self.turn(channel);
        if index == 0 && c.order.next > 0 && !c.order.ahead.is_empty() {
            out.extend(self.release_gap(channel, "next block"));
        }
        let c = self.turn(channel);
        let (ready, gap) = c.order.accept(delta, index, is_final);
        if gap {
            let gen = self.gen();
            let c = self.turn(channel);
            c.order.gen = gen;
            let missing = c.order.missing_text();
            out.push(Action::Timer {
                after: DELTA_GAP,
                timer: Timer::Gap {
                    channel: channel.to_string(),
                    gen,
                },
            });
            self.note(
                Some(channel),
                "prose",
                format!("held: delta {index} waits for delta(s) {missing} (out of order, #286)"),
                None,
            );
        }
        let ready = if lead {
            // The lead-in itself (the last ready, one whole block): what
            // came before it is checked, the block it ends judged.
            let mut before = ready;
            let own = before.pop();
            let mut ready = self.echo(channel, before);
            ready.extend(self.judge_echo(channel, true));
            ready.extend(own);
            ready
        } else {
            self.echo(channel, ready)
        };
        out.extend(self.assemble(channel, ready));
        out
    }

    /// Deltas in order through the lead-in check (`Echo`): returns those to
    /// read now. A block whose text so far is inside a lead-in read already
    /// is held until it is judged (`judge_echo`).
    fn echo(&mut self, channel: &str, deltas: Vec<Delta>) -> Vec<Delta> {
        let mut out = Vec::new();
        for d in deltas {
            if d.1 == 0 {
                out.extend(self.judge_echo(channel, true));
            }
            let fin = d.2;
            let c = self.turn(channel);
            if c.echo.passing {
                out.push(d);
            } else {
                c.echo.block.push_str(&fold(&d.0));
                if !may_echo(&c.lead_in, &c.echo.block) {
                    c.echo.passing = true;
                    out.append(&mut c.echo.held);
                    out.push(d);
                } else if c.echo.dropped {
                    self.note(
                        Some(channel),
                        "prose",
                        "dropped: the question's lead-in again (#323)".into(),
                        Some(d.0),
                    );
                } else {
                    c.echo.held.push(d);
                }
            }
            if fin {
                out.extend(self.judge_echo(channel, true));
            }
        }
        out
    }

    /// Judge the block the lead-in check holds: a repeat of a lead-in is
    /// dropped (noted), anything else is returned to be read. `ended`: the
    /// block ended, the next one starts fresh; else (a release point) its
    /// later deltas follow the verdict.
    fn judge_echo(&mut self, channel: &str, ended: bool) -> Vec<Delta> {
        let c = self.turn(channel);
        let held = std::mem::take(&mut c.echo.held);
        let repeat = !held.is_empty() && echoes(&c.lead_in, &c.echo.block);
        if ended {
            c.echo = Echo::default();
        } else if repeat {
            c.echo.dropped = true;
        } else if !held.is_empty() {
            c.echo.passing = true;
        }
        if !repeat {
            return held;
        }
        let text: String = held.iter().map(|d| d.0.as_str()).collect();
        self.note(
            Some(channel),
            "prose",
            "dropped: the question's lead-in again (#323)".into(),
            Some(text),
        );
        Vec::new()
    }

    /// A release point (a decision, a tool, the turn end): the block the
    /// lead-in check holds is judged now and read if it is no repeat.
    fn release_echo(&mut self, channel: &str) -> Vec<Action> {
        let held = self.judge_echo(channel, false);
        self.assemble(channel, held)
    }

    /// Release the deltas held for their order (#286) in index order, the
    /// missing ones skipped, and assemble them.
    fn release_gap(&mut self, channel: &str, why: &str) -> Vec<Action> {
        let c = self.turn(channel);
        let missing = c.order.missing_text();
        let ready = c.order.release();
        if ready.is_empty() {
            return Vec::new();
        }
        self.note(
            Some(channel),
            "prose",
            format!(
                "released: {} delta(s) held for their order without delta(s) {missing} ({why}, #286)",
                ready.len()
            ),
            None,
        );
        let ready = self.echo(channel, ready);
        self.assemble(channel, ready)
    }

    /// Assemble deltas (in order) into chunks and speak or hold them as
    /// `read_mode` says (module docs).
    fn assemble(&mut self, channel: &str, deltas: Vec<Delta>) -> Vec<Action> {
        let mut out = Vec::new();
        if deltas.is_empty() {
            return out;
        }
        let summaries = self.summaries();
        let skip_code = self.settings.verbosity == Verbosity::SkipCode;
        let minqueue = self.settings.minqueue;
        let mode = self.settings.read_mode;
        let c = self.turn(channel);
        // Every chunk is recorded for summaries; at `skip_code` a code
        // block's announcement is not spoken (#214). Each spoken chunk
        // notes whether it starts a paragraph; `breaks` counts the chunks
        // of this delta before the last paragraph end in it.
        let mut texts: Vec<(String, bool)> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut breaks: Option<usize> = None;
        // Summaries off: the prose kept for a summary while they were on
        // comes first, as it is (review 2026-10-16 #13).
        if !summaries {
            texts = c.take_kept();
        }
        let kept = texts.len();
        for (delta, index, is_final) in deltas {
            // `index` numbers the deltas of a message block (0, 1, 2, ...): a
            // new block restarts at 0 and starts a paragraph; the next delta of
            // the same block does not.
            if index == 0 && c.last_index.is_some_and(|i| i != 0) {
                c.new_para = true;
            }
            c.last_index = Some(index);
            // Taken for reading (`said`): a lead-in repeating it is dropped.
            let folded = fold(&delta);
            match c.said.last_mut() {
                Some(s) if index != 0 => s.push_str(&folded),
                // The empty end of a block a dropped lead-in closes.
                _ if delta.is_empty() => {}
                _ => c.said.push(folded),
            }
            c.said_open = !is_final;
            if c.ended {
                if index == 0 {
                    c.said_raw.clear();
                }
                c.said_raw.push_str(&delta);
            }
            for ch in c.assembler.feed(&delta, index, is_final) {
                match ch {
                    Chunk::Text(t) => {
                        c.prose.push((t.clone(), true));
                        texts.push((t, std::mem::take(&mut c.new_para)));
                    }
                    Chunk::Code {
                        summary,
                        lines,
                        end,
                    } => {
                        c.prose.push((summary.clone(), !skip_code));
                        if skip_code {
                            skipped.push(summary);
                        } else {
                            let para = std::mem::take(&mut c.new_para);
                            texts.push((code_block(&summary, &lines, &end), para));
                        }
                    }
                    Chunk::ParagraphBreak => {
                        c.new_para = true;
                        breaks = Some(texts.len());
                    }
                }
            }
            if is_final {
                c.new_para = true;
                breaks = Some(texts.len());
            }
        }
        if !summaries {
            // Read as it is, so a summary turned on later does not recap it.
            c.voiced = c.prose.len();
        }
        let settle = c.settle_armed;
        self.note_kept(channel, kept);
        for t in skipped {
            self.note(
                Some(channel),
                "code",
                "not spoken: verbosity skip_code".into(),
                Some(t),
            );
        }
        if summaries {
            for (t, _) in texts {
                self.note(
                    Some(channel),
                    "prose",
                    "kept for the summary (summaries on)".into(),
                    Some(t),
                );
            }
            // Late prose after turn_end restarts the settle window, so the
            // summary waits for the whole turn (#14).
            if settle {
                self.arm_settle(&mut out, channel);
            }
            return out;
        }
        let whole = self.whole;
        // A paragraph that ended in this delta (immediate, whole messages).
        let para_end = whole && mode == ReadMode::Immediate && breaks.is_some();
        if texts.is_empty() && !para_end {
            return out;
        }
        let c = self.turn(channel);
        let before = c.held_prose.len();
        c.held_prose.extend(texts);
        let ready = c.released
            || match mode {
                ReadMode::Immediate => !whole,
                ReadMode::Queue => c.held_prose.len() >= minqueue,
                ReadMode::Done | ReadMode::Final => false,
            };
        let upto = before + breaks.unwrap_or(0);
        if ready {
            self.flush_prose(&mut out, channel);
        } else if para_end && upto > 0 {
            self.flush_prose_upto(&mut out, channel, upto);
        }
        let held = self.turn(channel).held_prose.len();
        if held > 0 && !ready {
            let what = match mode {
                ReadMode::Done | ReadMode::Final => format!(
                    "held: waits for the turn end (read_mode {}), {held} chunk(s)",
                    mode.as_str()
                ),
                ReadMode::Immediate => format!(
                    "held: {held} chunk(s) wait for the end of the paragraph (send mode message)"
                ),
                ReadMode::Queue => {
                    format!("held: {held} chunk(s) wait for minqueue {minqueue} or the turn end")
                }
            };
            self.note(Some(channel), "prose", what, None);
        }
        out
    }

    /// A new turn (the user's prompt).
    pub fn turn_start(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        if self.turns.get(channel).is_some_and(|c| c.stale(turn, t)) {
            return Err(Stale);
        }
        let gen = self.gen();
        let settle = self.gen();
        let c = self.turn(channel);
        c.assembler = ProseAssembler::new();
        if t.is_some() {
            c.t = t;
            // `t` tells the older tools apart from here on: a prompt right
            // after a `turn_end` does not make its own first tool late.
            c.settled_t = None;
        }
        if let Some(old) = c.current.take() {
            if turn != Some(old.as_str()) {
                c.retired.push_back(old);
                if c.retired.len() > RETIRED_TURNS {
                    c.retired.pop_front();
                }
            }
        }
        c.current = turn.map(str::to_string);
        c.awaiting = false;
        c.questions = None;
        c.read_set = None;
        c.lead_in.clear();
        c.lead_in_taken = false;
        c.reply = None;
        c.replied = None;
        c.last_reply = None;
        c.flushed.clear();
        self.drop_held(channel, "turn_start");
        let c = self.turn(channel);
        c.said.clear();
        c.said_mark = 0;
        c.said_end = 0;
        c.said_raw.clear();
        c.said_open = false;
        c.asked.clear();
        let c = self.turn(channel);
        c.released = false;
        c.ended = false;
        c.skip_reply = false;
        c.new_para = false;
        c.last_index = None;
        c.order.next = 0;
        c.order.skipped.clear();
        c.prose.clear();
        c.voiced = 0;
        c.keep = 0;
        Self::cancel(c, gen, settle);
        Ok(vec![Action::Wipe {
            channel: channel.to_string(),
            resume: true,
        }])
    }

    /// Cancel the channel's summary work: in-flight and parked summaries
    /// land dead, the settle window is off, deferred and held decisions are
    /// dropped.
    fn cancel(c: &mut Turn, gen: u64, settle_gen: u64) {
        c.gen = gen;
        c.settle_gen = settle_gen;
        c.settle_armed = false;
        c.pending.clear();
        c.lead_in_wait = None;
        c.held = None;
        c.inflight = 0;
        c.last_token = 0;
    }

    /// The agent finished its turn.
    pub fn turn_end(
        &mut self,
        channel: &str,
        turn: Option<&str>,
        t: Option<f64>,
    ) -> Result<Vec<Action>, Stale> {
        if self.turns.get(channel).is_some_and(|c| c.stale(turn, t)) {
            return Err(Stale);
        }
        let mut out = Vec::new();
        self.earcon(&mut out, Earcon::TurnDone);
        // Deltas still held for their order are the end of the reply: they
        // go in order, without the missing ones (#286).
        let deltas = self.release_gap(channel, "turn_end");
        out.extend(deltas);
        out.extend(self.release_echo(channel));
        out.extend(self.take_reply(channel));
        let c = self.turn(channel);
        c.released = true;
        c.ended = true;
        c.batch_cut = false;
        c.keep = c.prose.len();
        c.settle(t);
        if !self.summaries() {
            self.hold_kept(channel);
        }
        self.flush_prose(&mut out, channel);
        let c = self.turn(channel);
        c.said_end = c.said.len();
        c.said_raw.clear();
        if self.summaries() {
            // Not yet: the turn's last prose can arrive after this (#14).
            self.arm_settle(&mut out, channel);
        }
        Ok(out)
    }

    /// A decision blocks the agent.
    pub fn ask(&mut self, channel: &str, ask: &Ask) -> Vec<Action> {
        // Of a tool use that asked nothing yet this turn.
        let mut new_use = false;
        if let Some(key) = ask.key() {
            let c = self.turn(channel);
            if c.asked.contains(&key) {
                // The same tool use's question again (a batch sent twice):
                // no earcon, no text.
                self.note(
                    Some(channel),
                    ask.kind.as_str(),
                    "dropped: the same question again".into(),
                    Some(ask.text.clone()),
                );
                return Vec::new();
            }
            new_use = c.asked.iter().all(|(id, _)| *id != key.0);
            c.asked.push(key);
        }
        self.turn(channel).settle(ask.t);
        // The lead-in before the decision (context first): deltas held for
        // their order go now (#286), and a block held as a possible repeat
        // of a lead-in is judged.
        let mut out = self.release_gap(channel, "decision");
        out.extend(self.release_echo(channel));
        let everything = self.settings.verbosity == Verbosity::Everything;
        let awaiting = self.turn(channel).awaiting;
        let set = match ask.set {
            Some((i, n)) if ask.kind == AskKind::Question && n >= 2 && i < n => Some((i, n)),
            _ => None,
        };
        // #320: without stepping every question of a set is read in order,
        // each its own decision; Up and Down move between them as sections.
        let read_all = !self.settings.question_step;
        if let Some((i, n)) = set.filter(|(i, _)| *i > 0 && !read_all) {
            // A later question of a set (#283): kept for the navigation.
            let body = decision::question_text(&ask.text, &ask.options, ask.multi);
            let kept = self
                .turns
                .get_mut(channel)
                .and_then(|c| c.questions.as_mut())
                .filter(|q| q.size == n);
            match kept {
                Some(q) => {
                    q.bodies[i] = Some(body.clone());
                    q.texts[i] = Some(ask.text.clone());
                    self.note(
                        Some(channel),
                        "question",
                        format!("kept for navigation: question {} of {n} (#283)", i + 1),
                        Some(body),
                    );
                    return out;
                }
                // Its first question never came: read it on its own.
                None => self.note(
                    Some(channel),
                    "question",
                    format!(
                        "question {} of {n} has no first question: read on its own (#283)",
                        i + 1
                    ),
                    None,
                ),
            }
        }
        let (text, kind) = match ask.kind {
            AskKind::Question => {
                // An agent that works on while a question waits can ask
                // another: that one gets its own chime.
                if !awaiting || new_use {
                    self.earcon(&mut out, Earcon::Choice);
                }
                let c = self.turn(channel);
                c.awaiting = true;
                let body = decision::question_text(&ask.text, &ask.options, ask.multi);
                // A lone question is a set of one (#283): the navigation
                // reaches it from the text and Left reads it again. A later
                // question whose first never came is read on its own.
                let size = match (set, ask.set) {
                    _ if read_all && set.is_some() => None,
                    (Some((0, n)), _) => Some(n),
                    (None, Some((i, _))) if i > 0 => None,
                    (None, _) => Some(1),
                    _ => None,
                };
                c.questions = match size {
                    Some(n) => {
                        let mut bodies = vec![None; n];
                        bodies[0] = Some(body.clone());
                        let mut texts = vec![None; n];
                        texts[0] = Some(ask.text.clone());
                        Some(QuestionSet {
                            size: n,
                            bodies,
                            texts,
                            reviewed: false,
                            notes: ask.notes.clone(),
                            hint: ask.hint.clone(),
                            hint_once: ask.hint_once.clone(),
                            current: 0,
                            entry: None,
                            heard: false,
                        })
                    }
                    _ => None,
                };
                if let (true, Some((i, n))) = (read_all, set) {
                    // Kept for the screen follower (#323).
                    let c = self.turn(channel);
                    if i == 0 || c.read_set.as_ref().is_none_or(|r| r.size != n) {
                        c.read_set = Some(ReadSet {
                            size: n,
                            texts: vec![None; n],
                            entries: vec![None; n],
                            current: 0,
                            reviewed: false,
                            following: false,
                        });
                    }
                    if let Some(r) = c.read_set.as_mut() {
                        r.texts[i] = Some(ask.text.clone());
                    }
                }
                let text = match set {
                    Some((i, n)) if i == 0 || read_all => decision::numbered_question(i, n, &body),
                    _ => body,
                };
                (text, "question")
            }
            AskKind::Permission => {
                if awaiting && !ask.standalone {
                    // The permission prompt the unanswered question also
                    // fires: drop it and consume the mark.
                    self.turn(channel).awaiting = false;
                    self.note(
                        Some(channel),
                        "permission",
                        "not spoken: the permission prompt of the question awaiting its \
                         answer (#11)"
                            .into(),
                        Some(decision::permission_text(&ask.text)),
                    );
                    return out;
                }
                self.earcon(&mut out, Earcon::Permission);
                (decision::permission_text(&ask.text), "permission")
            }
            AskKind::Plan => (decision::plan_text(&ask.text), "plan"),
            AskKind::Message => (ask.text.trim().to_string(), "message"),
        };
        let c = self.turn(channel);
        let lead_in = kind == "question" && std::mem::take(&mut c.lead_in_taken);
        if self.settings.read_mode == ReadMode::Final {
            match kind {
                "plan" => self.drop_chatter(channel, "text before the plan"),
                // The later questions of a set share the first one's.
                "question" if !lead_in && set.is_none_or(|(i, _)| i == 0) => {
                    self.drop_chatter(channel, "text before the question");
                }
                _ => {}
            }
        }
        let mut extras: Vec<&str> = Vec::new();
        // Read in order (#320), the notes and hints ride on the first
        // question of a set only.
        let later = read_all && set.is_some_and(|(i, _)| i > 0);
        if let (Some(n), false) = (&ask.notes, later) {
            extras.push(n);
        }
        if everything && !later {
            if let Some(h) = &ask.hint {
                extras.push(h);
            }
            if let Some(once) = &ask.hint_once {
                let c = self.turn(channel);
                if !c.hinted {
                    c.hinted = true;
                    extras.push(once);
                }
            }
        }
        let text = decision::with_extras(text, &extras);
        self.next_decision += 1;
        let item = Decision {
            id: self.next_decision,
            text,
            kind,
        };
        if self.summaries() {
            // The decision can beat its lead-in prose (separate hook
            // processes race): gather the lead-in after the settle window
            // and speak it first (#16).
            self.note(
                Some(channel),
                kind,
                "waits for the settle window (summaries on)".into(),
                Some(item.text.clone()),
            );
            self.turn(channel).pending.push(item);
            if ask.lead_in_pending {
                // The settle waits for the late lead-in too (#360).
                self.wait_lead_in(&mut out, channel, ask);
            }
            self.arm_settle(&mut out, channel);
        } else if ask.lead_in_pending || self.turn(channel).lead_in_wait.is_some() {
            // Its lead-in comes later (#360); the questions after it wait
            // with it, in order.
            let (text, kind) = (item.text.clone(), item.kind);
            self.turn(channel).pending.push(item);
            self.wait_lead_in(&mut out, channel, ask);
            self.note(
                Some(channel),
                kind,
                format!(
                    "waits for its lead-in (at most {} ms)",
                    LEAD_IN_WAIT.as_millis()
                ),
                Some(text),
            );
        } else if matches!(kind, "permission" | "message")
            && self.settings.read_mode == ReadMode::Final
        {
            // Read on its own: the held text waits for the turn end.
            let c = self.turn(channel);
            let held = std::mem::take(&mut c.held_prose);
            self.enqueue_or_hold(&mut out, channel, item, false);
            self.turn(channel).held_prose = held;
        } else {
            self.enqueue_or_hold(&mut out, channel, item, false);
        }
        out
    }

    /// A tool runs: the question (if any) was answered and the prose held
    /// so far is read (not in read mode `done` or `final`); at verbosity
    /// `everything` the tool is announced after it.
    pub fn tool(&mut self, channel: &str, name: &str, summary: &str) -> Vec<Action> {
        self.tool_as(channel, name, summary, false)
    }

    /// A subagent's tool runs in the main agent's session: it is only
    /// announced. The main agent did not go on, so its question still
    /// waits, and its held prose stays held.
    pub fn subagent_tool(&mut self, channel: &str, name: &str, summary: &str) -> Vec<Action> {
        self.tool_as(channel, name, summary, true)
    }

    /// Whether a tool started (`t`) before the channel's last `turn_start`,
    /// decision or `turn_end` and only arrives now: hook processes race, and
    /// Claude Code does not wait for a tool's. It answers nothing and starts
    /// no turn.
    pub fn late_tool(&self, channel: &str, t: Option<f64>) -> bool {
        let (Some(t), Some(c)) = (t, self.turns.get(channel)) else {
            return false;
        };
        c.t.is_some_and(|s| t < s) || c.settled_t.is_some_and(|s| t < s + TOOL_SLACK)
    }

    fn tool_as(&mut self, channel: &str, name: &str, summary: &str, subagent: bool) -> Vec<Action> {
        // The message before the tool is over: a block held as a possible
        // repeat of a lead-in is judged.
        let mut out = Vec::new();
        if !subagent {
            out = self.release_echo(channel);
            let c = self.turn(channel);
            c.awaiting = false;
            c.questions = None;
            c.read_set = None;
        }
        let summary = summary.trim();
        let text = if summary.is_empty() {
            format!("Running {}.", name.trim())
        } else {
            summary.to_string()
        };
        if self.turn(channel).skip_reply {
            self.note(
                Some(channel),
                "tool",
                "not announced: flushed reply".into(),
                Some(text),
            );
            return out;
        }
        let holds = matches!(self.settings.read_mode, ReadMode::Done | ReadMode::Final);
        if !subagent && !holds && !self.summaries() {
            // In whole messages the tool run is one release point; the
            // paragraph and batch rules keep holding after it (#235).
            if !self.whole {
                self.turn(channel).released = true;
            }
            out.extend(self.release_gap(channel, "tool"));
            self.flush_prose(&mut out, channel);
        }
        if self.settings.verbosity != Verbosity::Everything {
            self.note(
                Some(channel),
                "tool",
                format!(
                    "not announced: verbosity {}",
                    self.settings.verbosity.as_str()
                ),
                Some(text),
            );
            return out;
        }
        self.speak(&mut out, channel, text, false, "tool");
        out
    }

    /// The user answered the question: what was queued before is stale
    /// (#83). The channel's backlog is skipped and its item cut, summary
    /// work and held decisions are dropped, and a later summary covers only
    /// what comes after the answer. The turn goes on.
    pub fn answered(&mut self, channel: &str) -> Vec<Action> {
        let c = self.turn(channel);
        c.awaiting = false;
        c.questions = None;
        c.read_set = None;
        c.lead_in_taken = false;
        let (decisions, _) = self.catch_up(channel, "answered");
        self.drop_decisions(channel, decisions, "answered");
        vec![Action::Wipe {
            channel: channel.to_string(),
            resume: false,
        }]
    }

    /// Skip the channel to now: its held prose, the prose kept for a
    /// summary and its summary work (in flight, parked, settling) are
    /// dropped, each drop noted with `why` (#228). The decisions that
    /// waited for that work are returned for the caller to drop or speak,
    /// with whether anything was there to drop or release. The turn goes
    /// on: what comes later follows the usual rules.
    fn catch_up(&mut self, channel: &str, why: &str) -> (Vec<Decision>, bool) {
        let gen = self.gen();
        let settle = self.gen();
        let held = self.drop_held(channel, why);
        let summaries = self.summaries();
        let c = self.turn(channel);
        let kept = c.prose.len() - c.voiced;
        let (inflight, settling, old) = (c.inflight, c.settle_armed, c.gen);
        // The held ones came first.
        let mut decisions = c.held.take().map(|(_, v)| v).unwrap_or_default();
        decisions.append(&mut c.pending);
        c.voiced = c.prose.len();
        Self::cancel(c, gen, settle);
        if summaries && kept > 0 {
            self.note(
                Some(channel),
                "prose",
                format!("dropped: {kept} chunk(s) kept for the summary ({why})"),
                None,
            );
        }
        let parked = self
            .parked
            .values()
            .filter(|r| r.channel == channel && r.gen == old)
            .count();
        let mut work = Vec::new();
        if inflight > 0 {
            let s = if inflight == 1 {
                "summary"
            } else {
                "summaries"
            };
            work.push(format!("{inflight} {s} in flight"));
        }
        if parked > 0 {
            let s = if parked == 1 { "summary" } else { "summaries" };
            work.push(format!("{parked} {s} waiting for the earlier ones"));
        }
        if settling {
            work.push("the settle window".to_string());
        }
        let any = held > 0 || (summaries && kept > 0) || !work.is_empty() || !decisions.is_empty();
        if !work.is_empty() {
            self.note(
                Some(channel),
                "summary",
                format!("cancelled ({why}): {}", work.join(", ")),
                None,
            );
        }
        (decisions, any)
    }

    /// Drop `decisions` that waited for summary work, noted with `why`.
    fn drop_decisions(&mut self, channel: &str, decisions: Vec<Decision>, why: &str) {
        for d in decisions {
            self.note(
                Some(channel),
                d.kind,
                format!("dropped: waited for the summary ({why})"),
                Some(d.text),
            );
        }
    }

    /// `control stop` with the extension on: every channel is caught up
    /// (summaries in flight, parked, settling and held decisions are
    /// dropped too, #107). The driver stops L2.
    pub fn stop_all(&mut self) {
        for ch in self.channels() {
            self.turn(&ch).awaiting = false;
            let (decisions, _) = self.catch_up(&ch, "stop");
            self.drop_decisions(&ch, decisions, "stop");
        }
    }

    /// The flush hotkey (#228): `channel`, the session being read, is
    /// caught up and the rest of its reply is skipped: prose and tool
    /// announcements that arrive before its next turn (`turn_start`, or a
    /// woken one, `take_new_turn`) are dropped
    /// (noted `flushed reply`), while the decisions it asks are still read
    /// (a question needs an answer). Unlike an answer, a flush answers
    /// nothing: a question keeps its awaiting mark (its permission prompt
    /// stays silent, #11), and the decisions that waited for the cancelled
    /// summary are spoken now rather than lost. Other sessions keep their
    /// held prose, summary work and turns still arriving (flush scope
    /// `all` also calls `flush_ready` on them). The driver flushes its L2
    /// channel first. A channel without turn state is left alone.
    pub fn flush(&mut self, channel: &str) -> Vec<Action> {
        if !self.tracks(channel) {
            return Vec::new();
        }
        let c = self.turn(channel);
        c.skip_reply = true;
        c.flushed = c.after_end();
        let (decisions, _) = self.catch_up(channel, "flush");
        self.release(channel, decisions)
    }

    /// Flush scope `all` (#228) for a session other than the one being
    /// read: when its turn ended, its ready work is dropped (held prose,
    /// the prose kept for its summary, its summaries in flight, waiting or
    /// settling) and the decisions that waited for it are spoken now.
    /// `queued` says the driver dropped text of it from its L2 channel.
    /// When anything was flushed, late prose of that reply (#14) is
    /// skipped too, as for the session being read; its next reply is read
    /// as usual. `None` when it is still writing its reply (kept: it is
    /// read when done), has no turn state, or had nothing to drop.
    pub fn flush_ready(&mut self, channel: &str, queued: bool) -> Option<Vec<Action>> {
        if !self.tracks(channel) || self.writing(channel) {
            return None;
        }
        let flushed = self.turn(channel).after_end();
        let (decisions, any) = self.catch_up(channel, "flush");
        if !(any || queued) {
            return None;
        }
        let c = self.turn(channel);
        c.skip_reply = true;
        c.flushed = flushed;
        Some(self.release(channel, decisions))
    }

    /// Speak the decisions a flush released from the summary they waited
    /// for.
    fn release(&mut self, channel: &str, decisions: Vec<Decision>) -> Vec<Action> {
        let mut out = Vec::new();
        for d in decisions {
            self.note(
                Some(channel),
                d.kind,
                "spoken now: the summary it waited for was flushed".into(),
                Some(d.text.clone()),
            );
            self.speak(&mut out, channel, d.text, true, d.kind);
        }
        out
    }

    /// The channel is still writing its reply: it has turn state and its
    /// `turn_end` has not come since its last `turn_start` (flush scope
    /// `all` keeps it, #228).
    pub fn writing(&self, channel: &str) -> bool {
        self.turns.get(channel).is_some_and(|c| !c.ended)
    }

    /// Whether a message of `turn` and `t` belongs to an earlier turn.
    pub fn stale(&self, channel: &str, turn: Option<&str>, t: Option<f64>) -> bool {
        self.turns.get(channel).is_some_and(|c| c.stale(turn, t))
    }

    /// A tool, a decision or a woken `turn_start` came after the channel's
    /// turn ended, with no `turn_start` of the user (a background task or a subagent woke the agent): a
    /// new turn, so the driver starts a new batch (#243). True once per
    /// `turn_end`. The new reply starts fresh as after a `turn_start` (a
    /// flush of the last one does not skip it, it is held and still being
    /// written), but nothing is wiped: what the last reply queued stays,
    /// and so does its summary work.
    pub fn take_new_turn(&mut self, channel: &str) -> bool {
        match self.turns.get_mut(channel) {
            Some(c) if c.ended && !c.batch_cut => {
                c.batch_cut = true;
                c.released = false;
                c.ended = false;
                c.skip_reply = false;
                c.new_para = false;
                c.last_index = None;
                c.reply = None;
                c.replied = None;
                // What the turn read and asked stays (module docs, "Lead-in
                // once"): the woken turn's text and lead-in came before
                // the tool or question that starts it here.
                true
            }
            _ => false,
        }
    }

    /// The driver spoke (or, `stored`, kept while muted) a question in
    /// `channel` as L2 entry `entry` (#283): when a question set waits for
    /// its entry, that entry shows the set's questions from now on.
    pub fn bind_question(&mut self, channel: &str, entry: u64, stored: bool) {
        // A set read in order: its questions' entries, in order (#323).
        if let Some(r) = self
            .turns
            .get_mut(channel)
            .and_then(|c| c.read_set.as_mut())
        {
            if let Some(i) = (0..r.size).find(|i| r.entries[*i].is_none() && r.texts[*i].is_some())
            {
                r.entries[i] = Some(entry);
            }
        }
        if let Some(q) = self
            .turns
            .get_mut(channel)
            .and_then(|c| c.questions.as_mut())
        {
            if q.entry.is_none() {
                q.entry = Some(entry);
                q.heard = !stored;
            }
        }
    }

    /// The terminal shows `shown` of `channel`'s question set (#323, the
    /// screen follower): a question other than the current one is moved
    /// to (`Land` for a stepping set, `Entry` for a set read in order);
    /// the review screen is announced once (`Review`). `None`: nothing to
    /// do (no set, no match, the current question, reviewed already). A
    /// set read in order is followed from the first report on: only the
    /// question on screen is read (`read_set_aside`, owner 2026-10-16).
    pub fn question_shown(&mut self, channel: &str, shown: Shown) -> Option<ShownMove> {
        let c = self.turns.get_mut(channel)?;
        if let Some(q) = c.questions.as_mut() {
            return match shown {
                Shown::Review => (!q.reviewed).then(|| {
                    q.reviewed = true;
                    ShownMove::Review
                }),
                _ => {
                    let k = find_shown(&q.texts, shown)?;
                    if k == q.current || q.entry.is_none() {
                        return None;
                    }
                    self.land_on(channel, k, false).map(ShownMove::Land)
                }
            };
        }
        let r = c.read_set.as_mut()?;
        match shown {
            Shown::Review => {
                // No question on screen now (owner, 2026-10-16).
                r.following = true;
                r.current = r.size;
                (!r.reviewed).then(|| {
                    r.reviewed = true;
                    ShownMove::Review
                })
            }
            _ => {
                let k = find_shown(&r.texts, shown)?;
                let entry = r.entries[k]?;
                // The first report starts following the screen; the
                // question already current is not a move.
                r.following = true;
                if k == r.current {
                    return None;
                }
                r.current = k;
                Some(ShownMove::Entry {
                    entry,
                    index: k,
                    size: r.size,
                })
            }
        }
    }

    /// The entries of `channel`'s set read in order once a host follows it
    /// on screen (#323, owner 2026-10-16), each with whether L2 sets it
    /// aside: every question but the one on screen. Empty while nobody
    /// follows the set (every question is read in order, #320).
    pub fn read_set_aside(&self, channel: &str) -> Vec<(u64, bool)> {
        let Some(r) = self
            .turns
            .get(channel)
            .and_then(|c| c.read_set.as_ref())
            .filter(|r| r.following)
        else {
            return Vec::new();
        };
        r.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|e| (e, i != r.current)))
            .collect()
    }

    /// The entry of the question on screen of `channel`'s followed set
    /// read in order (#323), if a question is on screen.
    pub fn shown_entry(&self, channel: &str) -> Option<u64> {
        let r = self
            .turns
            .get(channel)?
            .read_set
            .as_ref()
            .filter(|r| r.following)?;
        r.entries.get(r.current).copied().flatten()
    }

    /// Whether `shown` is a question of the channel's set.
    pub fn asks(&self, channel: &str, shown: Shown) -> bool {
        self.turns.get(channel).is_some_and(|c| {
            let texts = c.questions.as_ref().map(|q| &q.texts);
            texts
                .or(c.read_set.as_ref().map(|r| &r.texts))
                .is_some_and(|t| find_shown(t, shown).is_some())
        })
    }

    /// Whether `channel` has a question set the screen can show (#323):
    /// a stepping set or one read in order.
    pub fn has_question_set(&self, channel: &str) -> bool {
        self.turns
            .get(channel)
            .is_some_and(|c| c.questions.is_some() || c.read_set.is_some())
    }

    /// "Review your answers." for the review screen (#323), spoken or,
    /// while muted, stored like any other speech.
    pub fn review_line(&self, channel: &str) -> Vec<Action> {
        let mut out = Vec::new();
        self.speak(
            &mut out,
            channel,
            "Review your answers.".into(),
            false,
            "review",
        );
        out
    }

    /// The L2 entry showing `channel`'s question set, once it was spoken.
    pub fn question_entry(&self, channel: &str) -> Option<u64> {
        self.turns
            .get(channel)
            .and_then(|c| c.questions.as_ref())
            .and_then(|q| q.entry)
    }

    /// The first L2 entry of `channel`'s question set, stepping or read in
    /// order (#323): an entry before it is the message text.
    pub fn first_set_entry(&self, channel: &str) -> Option<u64> {
        let c = self.turns.get(channel)?;
        if let Some(q) = c.questions.as_ref() {
            return q.entry;
        }
        c.read_set.as_ref()?.entries.iter().flatten().min().copied()
    }

    /// Where a skip of the text goes in `channel`'s set read in order: the
    /// entry of question 1, or of the question on screen when a host
    /// follows the set (#323), its index and the set's size.
    pub fn read_set_entry(&self, channel: &str) -> Option<(u64, usize, usize)> {
        let r = self.turns.get(channel)?.read_set.as_ref()?;
        let i = if r.following { r.current } else { 0 };
        Some((r.entries.get(i).copied().flatten()?, i, r.size))
    }

    /// `channel`'s question set: the current question (0-based) and the
    /// set's size (diagnostics, tests).
    pub fn question_set(&self, channel: &str) -> Option<(usize, usize)> {
        self.turns
            .get(channel)
            .and_then(|c| c.questions.as_ref())
            .map(|q| (q.current, q.size))
    }

    /// The text of question `k` of `channel`'s set: "Question k of N.", its
    /// body, the notes, the hint at verbosity `everything` and the once
    /// hint the first time the channel gets one.
    fn numbered(&mut self, channel: &str, k: usize) -> Option<String> {
        let everything = self.settings.verbosity == Verbosity::Everything;
        let c = self.turns.get_mut(channel)?;
        let q = c.questions.as_ref()?;
        let body = q.bodies.get(k)?.clone()?;
        let mut extras: Vec<String> = q.notes.iter().cloned().collect();
        if everything {
            extras.extend(q.hint.iter().cloned());
            if let Some(once) = q.hint_once.clone() {
                if !c.hinted {
                    c.hinted = true;
                    extras.push(once);
                }
            }
        }
        let size = q.size;
        let extras: Vec<&str> = extras.iter().map(String::as_str).collect();
        let text = if size >= 2 {
            decision::numbered_question(k, size, &body)
        } else {
            body
        };
        Some(decision::with_extras(text, &extras))
    }

    /// Move `channel`'s question set to question `k` (module docs).
    fn land_on(&mut self, channel: &str, k: usize, edge: bool) -> Option<Nav> {
        let text = self.numbered(channel, k)?;
        let q = self.turns.get_mut(channel)?.questions.as_mut()?;
        q.current = k;
        q.heard = true;
        Some(Nav {
            entry: q.entry?,
            text,
            index: k,
            size: q.size,
            edge,
        })
    }

    /// The question navigation (#283, module docs). `started`: the set's
    /// entry was taken by L2 (it is being read or was heard). Not started
    /// (the message text is being read, or the set is coming up, or it was
    /// only stored while muted), both steps go to question 1. Started, `Next` goes to the next question
    /// (the last one is an `edge`: nothing moves) and `Previous` to the one
    /// before (on question 1 it is read again). `None` when the channel has
    /// no set or its entry was not spoken yet.
    pub fn navigate(&mut self, channel: &str, step: Step, started: bool) -> Option<Nav> {
        self.question_entry(channel)?;
        let (current, size) = self.question_set(channel)?;
        let heard = self
            .turns
            .get(channel)
            .and_then(|c| c.questions.as_ref())
            .is_some_and(|q| q.heard);
        if !(started && heard) {
            return self.land_on(channel, 0, false);
        }
        match step {
            Step::Next => {
                let q = self.turns.get(channel)?.questions.as_ref()?;
                match (current + 1..size).find(|k| q.bodies[*k].is_some()) {
                    Some(k) => self.land_on(channel, k, false),
                    None => self.land_on(channel, current, true),
                }
            }
            Step::Previous => {
                let q = self.turns.get(channel)?.questions.as_ref()?;
                let k = (0..current)
                    .rev()
                    .find(|k| q.bodies[*k].is_some())
                    .unwrap_or(0);
                self.land_on(channel, k, false)
            }
        }
    }

    /// `channel`'s question set was skipped before it was heard (a flush,
    /// a stop or a mute dropped its unread entry, #283): the navigation
    /// starts at question 1 again.
    pub fn questions_unheard(&mut self, channel: &str) {
        if let Some(q) = self
            .turns
            .get_mut(channel)
            .and_then(|c| c.questions.as_mut())
        {
            q.heard = false;
        }
    }

    /// Up on a message with a question set (#283): question 1 again.
    pub fn rewind_questions(&mut self, channel: &str) -> Option<Nav> {
        self.question_entry(channel)?;
        self.land_on(channel, 0, false)
    }

    /// The channel closed (or was forgotten): free its turn state. Summary
    /// work still out lands dead.
    pub fn close(&mut self, channel: &str) {
        self.turns.remove(channel);
        // Its turn-end slots stay watched until `land_dead` (or the
        // watchdog) serves them, so the slots behind them (any session's)
        // move on. `apply` drops the release, as its channel
        // has no turn state (or a new gen) any more.
    }

    /// Summary work or decisions still to be read (`Agent::has_work`): a
    /// summary in flight, a parked one its turn still waits for, a settle
    /// window armed, decisions pending or held behind a summary.
    pub fn has_work(&self) -> bool {
        let live = |channel: &str, gen: u64| self.turns.get(channel).is_some_and(|c| c.gen == gen);
        self.turns
            .values()
            .any(|c| c.inflight > 0 || c.settle_armed || !c.pending.is_empty() || c.held.is_some())
            || self.parked.values().any(|r| live(&r.channel, r.gen))
    }

    /// The channel has turn state.
    pub fn tracks(&self, channel: &str) -> bool {
        self.turns.contains_key(channel)
    }

    /// `earcon {kind}`.
    pub fn play(&self, e: Earcon) -> Vec<Action> {
        let mut out = Vec::new();
        self.earcon(&mut out, e);
        out
    }

    /// `set mute_level`. Muting silences what is queued and playing.
    pub fn set_mute_level(&mut self, level: u8) -> Vec<Action> {
        self.settings.mute_level = level.min(crate::settings::MUTE_LEVEL_MAX);
        if self.settings.mute_level >= 1 {
            vec![Action::Silence]
        } else {
            Vec::new()
        }
    }

    // -- summaries ----------------------------------------------------------

    fn arm_settle(&mut self, out: &mut Vec<Action>, channel: &str) {
        let gen = self.gen();
        let after = self.settings.summaries.settle();
        let c = self.turn(channel);
        c.settle_gen = gen;
        c.settle_armed = true;
        out.push(Action::Timer {
            after,
            timer: Timer::Settle {
                channel: channel.to_string(),
                gen,
            },
        });
    }

    /// A timer fired. `focused` is the channel the user works in (its
    /// short turns are spoken at once rather than through the reorder
    /// buffer).
    pub fn fire(&mut self, timer: &Timer, focused: Option<&str>) -> Vec<Action> {
        let mut out = Vec::new();
        match timer {
            Timer::Settle { channel, gen } => {
                let Some(c) = self.turns.get_mut(channel) else {
                    return out;
                };
                if c.settle_gen != *gen || !c.settle_armed {
                    return out;
                }
                c.settle_armed = false;
                if c.lead_in_wait.is_some() {
                    // The late lead-in re-arms it (#360).
                    return out;
                }
                let items = std::mem::take(&mut c.pending);
                // read_mode final reads a permission on its own: only a
                // finished reply goes before it, the text between tools
                // waits for the turn end.
                let keep = c.keep;
                let alone = self.settings.read_mode == ReadMode::Final
                    && items
                        .iter()
                        .all(|d| matches!(d.kind, "permission" | "message"));
                if items.is_empty() {
                    self.maybe_summarize(&mut out, channel, false, None, focused);
                } else {
                    let upto = alone.then_some(keep);
                    let digesting = self.maybe_summarize(&mut out, channel, !alone, upto, focused);
                    for item in items {
                        self.enqueue_or_hold(&mut out, channel, item, digesting);
                    }
                }
            }
            Timer::HoldCap { channel, decision } => {
                let Some(c) = self.turns.get_mut(channel) else {
                    return out;
                };
                let holds = c
                    .held
                    .as_ref()
                    .is_some_and(|(_, items)| items.iter().any(|d| d.id == *decision));
                if holds {
                    // The summary is still out: the decision speaks now and
                    // the summary follows (bounded inversion).
                    let (_, items) = c.held.take().expect("checked");
                    for d in items {
                        self.speak(&mut out, channel, d.text, true, d.kind);
                    }
                }
            }
            Timer::Watchdog { seq } => {
                if let Some(release) = self.watched.remove(seq) {
                    if *seq >= self.serve_seq && !self.parked.contains_key(seq) {
                        self.land(&mut out, Some(*seq), release);
                    }
                }
            }
            Timer::LeadIn { channel, gen } => {
                if self
                    .turns
                    .get(channel)
                    .is_some_and(|c| c.lead_in_wait.as_ref().is_some_and(|w| w.gen == *gen))
                {
                    self.note(
                        Some(channel),
                        "question",
                        format!(
                            "read without its lead-in: none came in {} ms",
                            LEAD_IN_WAIT.as_millis()
                        ),
                        None,
                    );
                    self.release_lead_in_wait(&mut out, channel);
                }
            }
            Timer::Gap { channel, gen } => {
                // A gap timer from before the held deltas went is a no-op.
                if self.turns.get(channel).is_some_and(|c| c.order.gen == *gen) {
                    let why = format!("waited {} ms", DELTA_GAP.as_millis());
                    out.extend(self.release_gap(channel, &why));
                }
            }
        }
        out
    }

    /// Recap the channel's prose not yet voiced this turn. Short turn-end
    /// prose is spoken as it is; otherwise a summarizer job goes out.
    /// Returns true when a job went out (decisions then wait for it).
    /// `upto`: only the first chunks of the turn's prose, the rest waits.
    fn maybe_summarize(
        &mut self,
        out: &mut Vec<Action>,
        channel: &str,
        leadin: bool,
        upto: Option<usize>,
        focused: Option<&str>,
    ) -> bool {
        if !self.summaries() {
            // Turned off while the turn settled: read the kept prose as it
            // is rather than lose it (review 2026-10-16 #13).
            if self.hold_kept(channel) > 0 {
                self.flush_prose(out, channel);
            }
            return false;
        }
        let c = self.turn(channel);
        let end = upto.map_or(c.prose.len(), |n| n.clamp(c.voiced, c.prose.len()));
        let kept = &c.prose[c.voiced..end];
        let all: Vec<&str> = kept.iter().map(|(t, _)| t.as_str()).collect();
        let text = all.join(" ").trim().to_string();
        let chunks: Vec<(String, bool)> = kept
            .iter()
            .filter(|(_, read)| *read)
            .map(|(t, _)| (t.clone(), false))
            .collect();
        let raw: Vec<&str> = chunks.iter().map(|(t, _)| t.as_str()).collect();
        let raw = raw.join(" ");
        if text.is_empty() {
            return false;
        }
        c.voiced = end;
        if end == c.prose.len() {
            // Read now, as spoken prose: a reply repeating it is not.
            c.said_mark = c.said.len();
        }
        let gen = c.gen;
        if self.settings.mute_level > 0 {
            // Muted (#243): no summarizer run for text nobody hears now;
            // the prose is stored as it is.
            self.note(
                Some(channel),
                "summary",
                format!(
                    "not made: mute level {}, the prose is stored as it is",
                    self.settings.mute_level
                ),
                None,
            );
            self.speak_chunks(out, channel, chunks);
            return false;
        }
        if text.chars().count() < SUMMARY_MIN_CHARS && !leadin {
            if focused == Some(channel) {
                self.speak_chunks(out, channel, chunks);
            } else {
                // Joins the summary sequence, so a short turn finishing
                // after a long one does not overtake its summary (#88).
                let seq = self.alloc();
                let release = Release {
                    channel: channel.to_string(),
                    gen,
                    text: raw,
                    leadin: false,
                    digest: Digest::Short,
                };
                self.land(out, Some(seq), release);
            }
            return false;
        }
        self.next_token += 1;
        let token = self.next_token;
        let c = self.turn(channel);
        c.last_token = token;
        c.inflight += 1;
        let seq = if leadin { None } else { Some(self.alloc()) };
        if let Some(seq) = seq {
            self.watched.insert(
                seq,
                Release {
                    channel: channel.to_string(),
                    gen,
                    text: raw.clone(),
                    leadin: false,
                    digest: Digest::Failed,
                },
            );
            out.push(Action::Timer {
                after: self.settings.summaries.watchdog(),
                timer: Timer::Watchdog { seq },
            });
        }
        out.push(Action::Summarize(Job {
            token,
            channel: channel.to_string(),
            gen,
            text,
            raw,
            leadin,
            seq,
        }));
        true
    }

    /// Speak a decision now, or hold it behind the summary in flight
    /// (context first, #16/#21); the hold is capped.
    fn enqueue_or_hold(
        &mut self,
        out: &mut Vec<Action>,
        channel: &str,
        item: Decision,
        digesting: bool,
    ) {
        let cap = self.settings.summaries.hold_cap();
        let c = self.turn(channel);
        if digesting || c.inflight > 0 {
            let owner = c.last_token;
            let id = item.id;
            let (kind, text) = (item.kind, item.text.clone());
            let mut items = c.held.take().map(|(_, v)| v).unwrap_or_default();
            items.push(item);
            c.held = Some((owner, items));
            self.note(
                Some(channel),
                kind,
                "held behind the summary in flight (context first)".into(),
                Some(text),
            );
            out.push(Action::Timer {
                after: cap,
                timer: Timer::HoldCap {
                    channel: channel.to_string(),
                    decision: id,
                },
            });
        } else {
            self.flush_prose(out, channel);
            self.speak(out, channel, item.text, true, item.kind);
        }
    }

    /// The summarizer answered a job (`None`: SKIP, it had nothing to say).
    pub fn digest_done(&mut self, job: &Job, summary: Option<String>) -> Vec<Action> {
        let digest = match summary {
            Some(s) if s.trim().is_empty() => Digest::Failed,
            Some(s) => Digest::Summary(s),
            None => Digest::Skip,
        };
        self.digested(job, digest)
    }

    /// The summarizer call of a job failed: its raw text is read instead,
    /// also a lead-in's.
    pub fn digest_failed(&mut self, job: &Job) -> Vec<Action> {
        self.digested(job, Digest::Failed)
    }

    fn digested(&mut self, job: &Job, digest: Digest) -> Vec<Action> {
        let mut out = Vec::new();
        let mut held = Vec::new();
        if let Some(c) = self.turns.get_mut(&job.channel) {
            // Nothing of this turn is out any more: a decision held behind a
            // newer job that finished first goes too.
            let mut last = false;
            if c.gen == job.gen {
                c.inflight = c.inflight.saturating_sub(1);
                last = c.inflight == 0;
            }
            if c.held
                .as_ref()
                .is_some_and(|(owner, _)| last || *owner == job.token)
            {
                held = c.held.take().map(|(_, v)| v).unwrap_or_default();
            }
        }
        let release = Release {
            channel: job.channel.clone(),
            gen: job.gen,
            text: job.raw.clone(),
            leadin: job.leadin,
            digest,
        };
        self.land(&mut out, job.seq, release);
        for d in held {
            // Decisions after their context.
            self.speak(&mut out, &job.channel, d.text, true, d.kind);
        }
        out
    }

    fn alloc(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Park a release under its slot and release every consecutive ready
    /// slot. `None` bypasses the order (lead-ins). A slot already served (a
    /// worker answering after its watchdog) is ignored.
    fn land(&mut self, out: &mut Vec<Action>, seq: Option<u64>, release: Release) {
        let Some(seq) = seq else {
            self.apply(out, release);
            return;
        };
        if seq < self.serve_seq || self.parked.contains_key(&seq) {
            return;
        }
        self.watched.remove(&seq);
        self.parked.insert(seq, release);
        while let Some(r) = self.parked.remove(&self.serve_seq) {
            self.serve_seq += 1;
            self.apply(out, r);
        }
    }

    /// Serve the slots of the summaries that were cancelled (a new turn, an
    /// answer, a flush, a stop, a close): their late answers would be
    /// dropped, so the ones behind them wait for nothing. The driver calls
    /// it once everything a message cancels is cancelled.
    pub fn land_dead(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        let mut dead: Vec<u64> = self
            .watched
            .iter()
            .filter(|(_, r)| self.turns.get(&r.channel).map(|c| c.gen) != Some(r.gen))
            .map(|(seq, _)| *seq)
            .collect();
        dead.sort_unstable();
        for seq in dead {
            if let Some(release) = self.watched.remove(&seq) {
                self.land(&mut out, Some(seq), release);
            }
        }
        out
    }

    /// Speak a released summary: dropped if its channel moved on since
    /// dispatch. Without one the raw text is read (a turn's last message is
    /// always read), after the `summary_failed` chime when the call failed;
    /// only a lead-in the model had nothing to say about is dropped.
    fn apply(&mut self, out: &mut Vec<Action>, r: Release) {
        if self.turns.get(&r.channel).map(|c| c.gen) != Some(r.gen) {
            self.note(
                Some(&r.channel),
                "summary",
                "dropped: the session moved on (a new turn, an answer or a stop)".into(),
                Some(match r.digest {
                    Digest::Summary(s) => s,
                    _ => r.text,
                }),
            );
            return;
        }
        match r.digest {
            Digest::Summary(s) => {
                let text = as_spoken(&normalize_for_speech(&s));
                self.say(out, &r.channel, text, false, true, "summary");
            }
            Digest::Skip if r.leadin => self.note(
                Some(&r.channel),
                "summary",
                "lead-in dropped: the summarizer had nothing to say".into(),
                None,
            ),
            digest => {
                if digest == Digest::Failed {
                    self.earcon(out, Earcon::SummaryFailed);
                }
                self.say(out, &r.channel, as_spoken(&r.text), false, true, "prose");
            }
        }
    }

    /// Summary work in flight or waiting, for tests and diagnostics:
    /// (settling, pending decisions, held decisions, in flight).
    pub fn summary_state(&self, channel: &str) -> Option<(bool, usize, usize, u32)> {
        self.turns.get(channel).map(|c| {
            (
                c.settle_armed,
                c.pending.len(),
                c.held.as_ref().map_or(0, |(_, v)| v.len()),
                c.inflight,
            )
        })
    }
}
