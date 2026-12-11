//! Read-only scene data for the renderer. The camera is at the origin and
//! the world uses metres, with +X right, +Y up, and −Z forward at yaw zero.

use crate::Radians;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneTarget {
    pub center_m: [f64; 3],
    pub radius_m: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneView<'a> {
    /// Camera yaw, positive to the right.
    pub yaw: Radians,
    /// Camera pitch, positive upward.
    pub pitch: Radians,
    pub vertical_fov: Radians,
    pub targets: &'a [SceneTarget],
}
