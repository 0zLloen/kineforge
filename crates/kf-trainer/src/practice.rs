//! Unrecorded portable input adapter for the native practice mode.

use crate::session::{FrameMessage, Run, Settings, initial_controls};
use kf_core::input::{button, button_state};
use kf_core::{Button, InputEvent, Motion, Nanos, ValueScale};
use kf_sim::SimRecord;
use std::{io, time::Instant};

const MAX_EVENTS: usize = 4096;
const SCALE: f64 = 1024.0;

pub struct Practice {
    pub run: Run,
    epoch: Instant,
    seq: u32,
    events: Vec<InputEvent>,
    scratch: FrameMessage,
    overflow: bool,
}

impl Practice {
    pub fn new(settings: Settings) -> io::Result<Self> {
        Ok(Self {
            run: Run::new(settings.sim_config(ValueScale::X1024))?,
            epoch: Instant::now(),
            seq: 0,
            events: Vec::with_capacity(MAX_EVENTS),
            scratch: FrameMessage::buffered(),
            overflow: false,
        })
    }

    fn now(&self) -> Nanos {
        Nanos(i64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(i64::MAX))
    }

    pub fn motion(&mut self, x: f64, y: f64) {
        if x.is_finite() && y.is_finite() {
            self.push(InputEvent::Motion(Motion {
                t_ns: self.now(),
                src_ts_ns: None,
                source: 0,
                seq: self.seq,
                flags: 0,
                dx: (SCALE * x).round() as i32,
                dy: (SCALE * y).round() as i32,
            }));
        }
    }

    pub fn click(&mut self, pressed: bool) {
        self.push(InputEvent::Button(Button {
            t_ns: self.now(),
            src_ts_ns: None,
            source: 0,
            seq: self.seq,
            button: button::LEFT,
            state: if pressed { button_state::DOWN } else { 0 },
        }));
    }

    fn push(&mut self, input: InputEvent) {
        if self.events.len() == MAX_EVENTS {
            self.overflow = true;
        } else {
            self.events.push(input);
            self.seq = self.seq.wrapping_add(1);
        }
    }

    pub fn step(&mut self) -> io::Result<()> {
        if self.overflow {
            return Err(io::Error::other(
                "Input backlog exceeded. Restart practice to continue.",
            ));
        }
        let now = self.now();
        let start = initial_controls(now);
        let controls = if self.run.next_frame == 0 {
            start.as_slice()
        } else {
            &[]
        };
        self.run
            .step(now, now, controls, self.events.drain(..), &mut self.scratch)
    }

    pub fn records(&self) -> &[SimRecord] {
        &self.scratch.records
    }
}
