use crate::trajectory::{Trajectory, TrajectoryMetrics};
use kf_core::records::{frame_flags, target_event};
use kf_sim::{TraceEvent, geom};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct TargetTrajectories {
    // Keep an entry for targets whose windows are unavailable or have already
    // been reported. Their presence still makes a new target's window ambiguous.
    active: BTreeMap<u32, Option<Trajectory>>,
    frame_clean: bool,
}

impl TargetTrajectories {
    pub(crate) fn observe(&mut self, event: TraceEvent) -> Option<TrajectoryMetrics> {
        match event {
            TraceEvent::FrameStart { flags, input_gap } => {
                self.frame_clean = !input_gap && flags & frame_flags::CATCH_UP_CAPPED == 0;
                if !self.frame_clean {
                    self.interrupt();
                }
            }
            TraceEvent::Boundary(_) => self.interrupt(),
            TraceEvent::TrackingSample { .. } => {}
            TraceEvent::Target {
                target,
                tau_ns,
                aim: [yaw, pitch],
            } => match target.event {
                target_event::SPAWN => {
                    let trajectory = if self.frame_clean && self.active.is_empty() {
                        Trajectory::new(tau_ns, geom::forward(yaw, pitch), target.pos_m)
                    } else {
                        self.interrupt();
                        None
                    };
                    self.active.insert(target.target, trajectory);
                }
                target_event::KILL | target_event::DESPAWN => {
                    self.active.remove(&target.target);
                }
                _ => {}
            },
            TraceEvent::Motion {
                tau_ns,
                aim: [yaw, pitch],
                ..
            } => {
                if let Some(Some(trajectory)) = self.active.values_mut().next() {
                    trajectory.push(tau_ns, geom::forward(yaw, pitch));
                }
            }
            TraceEvent::Shot {
                shot,
                tau_ns,
                aim: [yaw, pitch],
            } => {
                return self
                    .active
                    .get_mut(&shot.target?)?
                    .take()?
                    .finish(tau_ns, geom::forward(yaw, pitch));
            }
        }
        None
    }

    fn interrupt(&mut self) {
        for trajectory in self.active.values_mut() {
            *trajectory = None;
        }
    }
}
