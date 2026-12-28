//! What a shader may ask for. A package over a limit is refused before it reaches a GPU.

/// The caps a package is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub passes: usize,
    /// Textures one pass reads.
    pub inputs: usize,
    pub parameters: usize,
    pub feedback: usize,
    pub assets: usize,
    /// Width and height of any texture a package fixes the size of.
    pub texture_side: u32,
    pub asset_bytes: usize,
    pub source_bytes: usize,
    pub manifest_bytes: usize,
    /// Tokens a source may grow to when its macros are expanded.
    pub expanded_tokens: u64,
    /// Depth of brackets, and of operators without brackets around them.
    pub nesting: usize,
    /// Statements and expressions one pass may reach.
    pub instructions: usize,
    pub loop_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            passes: 24,
            inputs: 8,
            parameters: 128,
            feedback: 4,
            assets: 8,
            texture_side: 4096,
            asset_bytes: 32 << 20,
            source_bytes: 256 << 10,
            manifest_bytes: 256 << 10,
            expanded_tokens: 200_000,
            nesting: 64,
            instructions: 60_000,
            loop_depth: 6,
        }
    }
}
