//! Flush, back, restart and stop as the hotkeys and the protocol's
//! `control` carry them out: on the agent when it is enabled, else on the
//! channels, else on the reader itself. The callers hold the admission lock
//! and do their own reporting (a log line and chimes, or a reply).
use crate::protocol::reader_failure;
use crate::wire::Failure;
use crate::{agent_ext, channels_ext};
use sonara_agent::{Agent, Back, FlushReport, FlushScope, Flushed};
use sonara_channels::Channels;
use sonara_reader::{Control, ReaderHandle};

/// The layers there are now.
pub struct Controls<'a> {
    pub reader: &'a ReaderHandle,
    pub channels: Option<&'a Channels>,
    pub agent: Option<&'a Agent>,
}

impl Controls<'_> {
    /// A playback control for whatever is read (no channel named).
    pub fn control(&self, c: Control) -> Result<(), Failure> {
        match self.channels {
            Some(ch) => ch.control(c, None).map_err(channels_ext::failure),
            None => self.reader.control(c).map_err(reader_failure),
        }
    }

    /// Flush (#228): stop only the session being read (its item, unread
    /// text and summary work); the other sessions are read next as usual.
    /// Without channels it is a stop, which has no scope.
    pub fn flush(&self) -> Result<(FlushReport, Option<FlushScope>), Failure> {
        if let Some(a) = self.agent {
            let report = a.flush().map_err(agent_ext::failure)?;
            return Ok((report, Some(a.settings().flush_scope)));
        }
        let report = |flushed| FlushReport {
            flushed,
            others: Vec::new(),
        };
        if let Some(ch) = self.channels {
            let flushed = ch.stop_reading("flush").map_err(channels_ext::failure)?;
            return Ok((report(flushed), Some(FlushScope::Session)));
        }
        let had = self
            .reader
            .state()
            .is_ok_and(|s| s.now_playing.is_some() || s.queued > 0);
        self.stop()?;
        Ok((
            report(if had {
                Flushed::Direct
            } else {
                Flushed::Nothing
            }),
            None,
        ))
    }

    /// Back one section (#299). `None` without channels: the reader's own
    /// previous chunk.
    pub fn back(&self) -> Result<Option<Back>, Failure> {
        match (self.agent, self.channels) {
            (Some(a), _) => a.back().map(Some).map_err(agent_ext::failure),
            (None, Some(ch)) => ch.back().map(Some).map_err(channels_ext::failure),
            (None, None) => self.control(Control::Previous).map(|()| None),
        }
    }

    /// The message again from the top; with the agent, one with a question
    /// set with its question 1 (#283). The session, when the agent knows it.
    pub fn restart(&self) -> Result<Option<String>, Failure> {
        match self.agent {
            Some(a) => a.restart().map_err(agent_ext::failure),
            None => self.control(Control::Restart).map(|()| None),
        }
    }

    /// Stop everything; with the agent also the summaries cooking and the
    /// held decisions.
    pub fn stop(&self) -> Result<(), Failure> {
        match self.agent {
            Some(a) => a.stop().map_err(agent_ext::failure),
            None => self.control(Control::Stop),
        }
    }
}
