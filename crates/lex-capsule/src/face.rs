/// Proportions of the resting LEX face in logical pixels.
pub struct Geometry {
    pub width: f32,
    pub height: f32,
    pub eye_width: f32,
    pub eye_height: f32,
    pub eye_offset: f32,
}

pub const IDLE: Geometry = Geometry {
    width: 106.,
    height: 34.,
    eye_width: 20.,
    eye_height: 5.8,
    eye_offset: 16.6,
};
