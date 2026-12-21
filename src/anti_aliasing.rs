#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum AntiAliasing {
    #[default]
    None,
    MSAA4x,
    TAA(TAAConfig),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TAAConfig {
    /// Keep the camera stable and use scene alpha as the fraction left unfiltered.
    pub coverage: bool,
    /// Motion-dependent sharpening from 0 to 1. Only affects the displayed frame.
    pub detail: f32,
    pub show_mask: bool,
}

impl AntiAliasing {
    pub fn sample_count(self) -> u32 {
        match self {
            AntiAliasing::None | AntiAliasing::TAA(_) => 1,
            AntiAliasing::MSAA4x => 4,
        }
    }

    pub(crate) fn taa(self) -> Option<TAAConfig> {
        match self {
            Self::TAA(config) => Some(config),
            _ => None,
        }
    }
}
