//! Compiled pipelines kept between runs.

use crate::GpuContext;
use std::io;
use std::path::{Path, PathBuf};
use switchy_digest::sha256;

/// The file starts with this, then the SHA-256 of the driver's data, then the data. The
/// number changes with the layout.
const MAGIC: &[u8; 16] = b"bmux-gpu-cache1\n";
const HEADER: usize = MAGIC.len() + 32;

/// A pipeline cache stored in a file. Only Vulkan has one; elsewhere drivers keep their own.
#[derive(Debug)]
pub struct PipelineCacheFile {
    cache: wgpu::PipelineCache,
    path: PathBuf,
    loaded: usize,
}

impl PipelineCacheFile {
    /// Opens the cache called `name` in `directory` for the context's device: the saved one
    /// if it is intact, else an empty one. `None` where the device has no pipeline cache.
    /// Pass [`Self::cache`] to every pipeline made, then [`Self::save`].
    #[must_use]
    pub fn open(context: &GpuContext, directory: &Path, name: &str) -> Option<Self> {
        if !context.granted().pipeline_cache {
            return None;
        }
        let key = wgpu::util::pipeline_cache_key(&context.adapter().get_info())?;
        let path = directory.join(format!("{name}-{key}"));
        let data = std::fs::read(&path).ok().and_then(|file| checked(&file));
        // SAFETY: `data` was returned by `PipelineCache::get_data`: only `save` writes a file
        // with this header, and the digest shows that it is whole. wgpu itself rejects data
        // from another device or driver version, and `fallback` then starts an empty cache.
        let cache = unsafe {
            context
                .device()
                .create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                    label: Some("bmux pipeline cache"),
                    data: data.as_deref(),
                    fallback: true,
                })
        };
        Some(Self {
            cache,
            path,
            loaded: data.map_or(0, |data| data.len()),
        })
    }

    /// The cache, for pipeline descriptors.
    #[must_use]
    pub const fn cache(&self) -> &wgpu::PipelineCache {
        &self.cache
    }

    /// Bytes of driver data the file held; 0 for a cold start.
    #[must_use]
    pub const fn loaded_bytes(&self) -> usize {
        self.loaded
    }

    /// Where the cache is stored.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the cache, replacing the file whole. It can take a while: call it off the
    /// drawing thread, after the pipelines are made. Returns the driver data's size.
    ///
    /// # Errors
    ///
    /// * The directory or file cannot be written.
    pub fn save(&self) -> io::Result<usize> {
        let Some(data) = self.cache.get_data() else {
            return Ok(0);
        };
        let mut file = Vec::with_capacity(HEADER + data.len());
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&sha256(&data));
        file.extend_from_slice(&data);
        if let Some(directory) = self.path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        // Two processes may save at once; each renames its own whole file.
        let partial = self
            .path
            .with_extension(format!("{}.partial", std::process::id()));
        std::fs::write(&partial, &file)
            .and_then(|()| std::fs::rename(&partial, &self.path))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&partial);
            })?;
        Ok(data.len())
    }
}

/// The driver data of an intact cache file.
fn checked(file: &[u8]) -> Option<Vec<u8>> {
    let (header, data) = file.split_at_checked(HEADER)?;
    let (magic, digest) = header.split_at(MAGIC.len());
    (magic == MAGIC && digest == sha256(data).as_slice()).then(|| data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_intact_file_is_used() {
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&sha256(b"driver data"));
        file.extend_from_slice(b"driver data");
        assert_eq!(checked(&file).as_deref(), Some(&b"driver data"[..]));
        assert_eq!(checked(&file[..file.len() - 1]), None, "cut short");
        assert_eq!(checked(&file[..20]), None);
        file[HEADER] ^= 1;
        assert_eq!(checked(&file), None, "changed");
    }
}
