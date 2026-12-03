use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info};

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use super::command::{SequencerCommand, execute_command};
use super::context::ExecutionContext;

/// State of a sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum SequenceState {
    Idle = 0,
    Running = 1,
    Paused = 2,
    Completed = 3,
    Failed = 4,
    Cancelled = 5,
}

impl SequenceState {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Idle,
            1 => Self::Running,
            2 => Self::Paused,
            3 => Self::Completed,
            4 => Self::Failed,
            5 => Self::Cancelled,
            _ => Self::Idle,
        }
    }
}

/// An observation sequence: an ordered list of commands with lifecycle management.
pub struct Sequence {
    pub name: String,
    pub description: Option<String>,
    pub commands: Vec<SequencerCommand>,
    state: Arc<AtomicU8>,
    resume_notify: Arc<Notify>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    /// When the sequence was stopped with [`stop`](Self::stop). A sequence
    /// that completes or fails by itself does so in its own task and does
    /// not set this: [`finished_at`](Self::finished_at) covers all three.
    pub completed_at: Option<DateTime<Utc>>,
    /// When the sequence reached the state it ended in.
    finished_at: Arc<std::sync::Mutex<Option<DateTime<Utc>>>>,
    execution_handle: Option<JoinHandle<()>>,
}

/// Move `state` to the terminal state `end` if the sequence is still under
/// way, and note the time. A sequence that has ended stays as it ended: a
/// command that fails just as the sequence is stopped does not turn
/// "cancelled" into "failed".
fn finish(
    state: &AtomicU8,
    finished_at: &std::sync::Mutex<Option<DateTime<Utc>>>,
    end: SequenceState,
) -> bool {
    finish_from(
        state,
        finished_at,
        &[SequenceState::Running, SequenceState::Paused],
        end,
    )
}

/// [`finish`], from one of the states in `from` only.
fn finish_from(
    state: &AtomicU8,
    finished_at: &std::sync::Mutex<Option<DateTime<Utc>>>,
    from: &[SequenceState],
    end: SequenceState,
) -> bool {
    for &under_way in from {
        if state
            .compare_exchange(
                under_way as u8,
                end as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            *finished_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Utc::now());
            return true;
        }
    }
    false
}

impl Sequence {
    /// Create a new sequence.
    pub fn new(name: impl Into<String>, commands: Vec<SequencerCommand>) -> Self {
        Self {
            name: name.into(),
            description: None,
            commands,
            state: Arc::new(AtomicU8::new(SequenceState::Idle as u8)),
            resume_notify: Arc::new(Notify::new()),
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            finished_at: Arc::new(std::sync::Mutex::new(None)),
            execution_handle: None,
        }
    }

    /// Get the current state.
    pub fn state(&self) -> SequenceState {
        SequenceState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn set_state(&self, s: SequenceState) {
        self.state.store(s as u8, Ordering::Release);
    }

    /// Start the sequence.
    ///
    /// The context is consumed by the background task. Commands execute sequentially.
    pub fn start(&mut self, ctx: Arc<ExecutionContext>) {
        if self.state() != SequenceState::Idle {
            return;
        }

        self.set_state(SequenceState::Running);
        self.started_at = Some(Utc::now());

        let commands = self.commands.clone();
        let state = Arc::clone(&self.state);
        let resume_notify = Arc::clone(&self.resume_notify);
        let finished_at = Arc::clone(&self.finished_at);
        let name = self.name.clone();

        self.execution_handle = Some(tokio::spawn(async move {
            info!(sequence = name, "sequence started");
            run_sequence(commands, ctx, state, resume_notify, finished_at, &name).await;
        }));
    }

    /// Stop (cancel) the sequence.
    pub fn stop(&mut self) {
        if self.state() != SequenceState::Running && self.state() != SequenceState::Paused {
            return;
        }

        if !finish(&self.state, &self.finished_at, SequenceState::Cancelled) {
            // It ended by itself between the look above and here.
            return;
        }
        self.completed_at = self.finished_at();

        if let Some(handle) = self.execution_handle.take() {
            handle.abort();
        }

        // Wake any paused waiter
        self.resume_notify.notify_one();
        info!(sequence = self.name, "sequence cancelled");
    }

    /// Pause the sequence. The command that is running goes on to its end;
    /// the next one waits for [`resume`](Self::resume). Paused during its
    /// last command, the sequence completes when it is resumed.
    pub fn pause(&self) {
        if self.state() == SequenceState::Running {
            self.set_state(SequenceState::Paused);
            debug!(sequence = self.name, "sequence paused");
        }
    }

    /// Resume a paused sequence.
    pub fn resume(&self) {
        if self.state() == SequenceState::Paused {
            self.set_state(SequenceState::Running);
            self.resume_notify.notify_one();
            debug!(sequence = self.name, "sequence resumed");
        }
    }

    /// When the sequence finished, however it did: completed, failed or
    /// stopped. `None` while it has not.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        *self
            .finished_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns true if the sequence has finished (completed, failed, or cancelled).
    pub fn is_finished(&self) -> bool {
        matches!(
            self.state(),
            SequenceState::Completed | SequenceState::Failed | SequenceState::Cancelled
        )
    }
}

impl Drop for Sequence {
    fn drop(&mut self) {
        if let Some(handle) = self.execution_handle.take() {
            handle.abort();
        }
    }
}

/// Internal execution loop for a sequence.
async fn run_sequence(
    commands: Vec<SequencerCommand>,
    ctx: Arc<ExecutionContext>,
    state: Arc<AtomicU8>,
    resume_notify: Arc<Notify>,
    finished_at: Arc<std::sync::Mutex<Option<DateTime<Utc>>>>,
    name: &str,
) {
    for (i, cmd) in commands.iter().enumerate() {
        // Check for cancellation
        let current = SequenceState::from_u8(state.load(Ordering::Acquire));
        if current == SequenceState::Cancelled {
            debug!(sequence = name, step = i, "sequence cancelled, stopping");
            return;
        }

        // Handle pause — wait on Notify instead of busy-polling
        while SequenceState::from_u8(state.load(Ordering::Acquire)) == SequenceState::Paused {
            debug!(sequence = name, step = i, "paused, waiting for resume");
            resume_notify.notified().await;

            // Check if we were cancelled while paused
            if SequenceState::from_u8(state.load(Ordering::Acquire)) == SequenceState::Cancelled {
                return;
            }
        }

        debug!(sequence = name, step = i, "executing command");

        match execute_command(cmd, &ctx).await {
            Ok(()) => {
                debug!(sequence = name, step = i, "command completed");
            }
            Err(e) => {
                error!(sequence = name, step = i, error = %e, "command failed");
                finish(&state, &finished_at, SequenceState::Failed);
                return;
            }
        }
    }

    // All commands have run. A sequence paused meanwhile is not over until
    // it is let go: it completes at the resume, or is stopped instead.
    loop {
        match SequenceState::from_u8(state.load(Ordering::Acquire)) {
            SequenceState::Paused => {
                debug!(
                    sequence = name,
                    "paused after the last command, waiting for resume"
                );
                resume_notify.notified().await;
            }
            // Only a running sequence completes; if it was paused just now,
            // go round and wait.
            SequenceState::Running => {
                if finish_from(
                    &state,
                    &finished_at,
                    &[SequenceState::Running],
                    SequenceState::Completed,
                ) {
                    info!(sequence = name, "sequence completed");
                    return;
                }
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::device::mock::MockMount;

    fn context() -> Arc<ExecutionContext> {
        Arc::new(ExecutionContext::new(Arc::new(MockMount::default())))
    }

    /// A command that takes `seconds` and succeeds.
    fn wait(seconds: f64) -> SequencerCommand {
        SequencerCommand::WaitMinutes {
            minutes: seconds / 60.0,
        }
    }

    /// A command that fails at once: the context has nothing to focus with.
    fn fail() -> SequencerCommand {
        SequencerCommand::AutoFocus {
            timeout_seconds: None,
        }
    }

    /// Let `seconds` pass and everything that is due run.
    async fn pass(seconds: u64) {
        for _ in 0..seconds * 4 {
            tokio::time::advance(Duration::from_millis(250)).await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_sequence_runs_its_commands_and_completes() {
        let mut sequence = Sequence::new("two waits", vec![wait(2.0), wait(3.0)]);
        assert_eq!(sequence.state(), SequenceState::Idle);
        assert!(!sequence.is_finished() && sequence.finished_at().is_none());
        sequence.start(context());
        assert_eq!(sequence.state(), SequenceState::Running);
        pass(4).await;
        assert_eq!(sequence.state(), SequenceState::Running);
        pass(2).await;
        assert_eq!(sequence.state(), SequenceState::Completed);
        assert!(sequence.is_finished() && sequence.finished_at().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_command_fails_the_sequence_and_the_rest_is_not_run() {
        let mut sequence = Sequence::new("fails", vec![wait(1.0), fail(), wait(100.0)]);
        sequence.start(context());
        pass(2).await;
        assert_eq!(sequence.state(), SequenceState::Failed);
        assert!(sequence.finished_at().is_some());
    }

    // Paused while its last command runs, a sequence used to stay paused
    // for good: the task ended without completing it, and a resume then
    // left it "running" with nothing running.
    #[tokio::test(start_paused = true)]
    async fn a_sequence_paused_during_its_last_command_completes_when_resumed() {
        let mut sequence = Sequence::new("paused late", vec![wait(2.0)]);
        sequence.start(context());
        pass(1).await;
        sequence.pause();
        pass(5).await;
        // The command has ended; the sequence waits to be let go.
        assert_eq!(sequence.state(), SequenceState::Paused);
        assert!(!sequence.is_finished());
        sequence.resume();
        pass(1).await;
        assert_eq!(sequence.state(), SequenceState::Completed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_holds_the_next_command_until_resumed() {
        let mut sequence = Sequence::new("paused", vec![wait(2.0), wait(2.0)]);
        sequence.start(context());
        pass(1).await;
        sequence.pause();
        pass(10).await;
        assert_eq!(sequence.state(), SequenceState::Paused);
        sequence.resume();
        pass(1).await;
        // The second command only started at the resume.
        assert_eq!(sequence.state(), SequenceState::Running);
        pass(2).await;
        assert_eq!(sequence.state(), SequenceState::Completed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_sequence_is_cancelled_and_stays_so() {
        let mut sequence = Sequence::new("stopped", vec![wait(2.0), fail()]);
        sequence.start(context());
        pass(1).await;
        sequence.stop();
        assert_eq!(sequence.state(), SequenceState::Cancelled);
        assert!(sequence.finished_at().is_some() && sequence.completed_at.is_some());
        pass(10).await;
        assert_eq!(sequence.state(), SequenceState::Cancelled);
        // None of these does anything to a sequence that is over.
        sequence.resume();
        sequence.pause();
        sequence.start(context());
        sequence.stop();
        assert_eq!(sequence.state(), SequenceState::Cancelled);

        // Stopped while paused.
        let mut paused = Sequence::new("stopped in a pause", vec![wait(2.0), wait(2.0)]);
        paused.start(context());
        paused.pause();
        paused.stop();
        pass(10).await;
        assert_eq!(paused.state(), SequenceState::Cancelled);
    }

    /// Any order of what a caller can do, with time passing in between.
    mod prop {
        use proptest::prelude::*;

        use super::*;

        #[derive(Debug, Clone)]
        enum Step {
            Start,
            Pause,
            Resume,
            Stop,
            /// Seconds go by.
            Pass(u64),
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                3 => Just(Step::Start),
                3 => Just(Step::Pause),
                3 => Just(Step::Resume),
                1 => Just(Step::Stop),
                5 => (1u64..4).prop_map(Step::Pass),
            ]
        }

        fn commands() -> impl Strategy<Value = Vec<SequencerCommand>> {
            proptest::collection::vec(
                prop_oneof![
                    5 => (1u32..4).prop_map(|seconds| wait(f64::from(seconds))),
                    1 => Just(fail()),
                ],
                0..5,
            )
        }

        async fn check(
            commands: Vec<SequencerCommand>,
            steps: Vec<Step>,
        ) -> Result<(), TestCaseError> {
            let fails = commands
                .iter()
                .any(|command| matches!(command, SequencerCommand::AutoFocus { .. }));
            let mut sequence = Sequence::new("any", commands);
            let mut started = false;
            let mut stopped = false;
            let mut over: Option<SequenceState> = None;
            for (index, step) in steps.iter().enumerate() {
                let before = sequence.state();
                match step {
                    Step::Start => {
                        sequence.start(context());
                        started = true;
                    }
                    Step::Pause => sequence.pause(),
                    Step::Resume => sequence.resume(),
                    Step::Stop => {
                        sequence.stop();
                        if matches!(before, SequenceState::Running | SequenceState::Paused) {
                            stopped = true;
                            prop_assert_eq!(sequence.state(), SequenceState::Cancelled);
                        }
                    }
                    Step::Pass(seconds) => pass(*seconds).await,
                }
                let now = sequence.state();
                // Not started, nothing happens.
                if !started {
                    prop_assert_eq!(now, SequenceState::Idle, "step {}", index);
                }
                // What is over stays as it ended.
                if let Some(ended) = over {
                    prop_assert_eq!(now, ended, "step {}: {:?}", index, step);
                }
                if sequence.is_finished() {
                    over = Some(now);
                    prop_assert!(sequence.finished_at().is_some(), "step {}", index);
                }
                if stopped {
                    prop_assert_eq!(now, SequenceState::Cancelled, "step {}", index);
                }
            }

            // Let go and given time, a started sequence always ends.
            sequence.resume();
            pass(20).await;
            let end = sequence.state();
            if !started {
                prop_assert_eq!(end, SequenceState::Idle);
                return Ok(());
            }
            prop_assert!(sequence.is_finished(), "ended {:?}", end);
            prop_assert!(sequence.finished_at().is_some());
            if stopped {
                prop_assert_eq!(end, SequenceState::Cancelled);
            } else if fails {
                prop_assert_eq!(end, SequenceState::Failed);
            } else {
                prop_assert_eq!(end, SequenceState::Completed);
            }
            Ok(())
        }

        proptest! {
            #[test]
            fn a_started_sequence_always_ends_and_stays_ended(
                commands in commands(),
                steps in proptest::collection::vec(step(), 0..14),
            ) {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap()
                    .block_on(check(commands, steps))?;
            }
        }
    }
}
