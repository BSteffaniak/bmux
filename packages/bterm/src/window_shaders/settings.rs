//! `[bterm.shaders]`, taken from the configuration files whenever they are saved.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use bmux_shader_control::{FileWatch, ShaderConfiguration};

type Read = Box<dyn FnMut() -> Result<ShaderConfiguration, String> + Send>;
/// What was read last, and not taken yet.
type News = Arc<Mutex<Option<Result<ShaderConfiguration, String>>>>;

/// Where the settings are, and how they are read.
pub struct Settings {
    files: Vec<PathBuf>,
    read: Option<Read>,
    news: News,
    watch: Option<FileWatch>,
}

impl Settings {
    pub fn new(
        files: Vec<PathBuf>,
        read: impl FnMut() -> Result<ShaderConfiguration, String> + Send + 'static,
    ) -> Self {
        Self {
            files,
            read: Some(Box::new(read)),
            news: News::default(),
            watch: None,
        }
    }

    /// Of a configuration's own files. `None` if its shaders come from none.
    pub fn of(configuration: &crate::configuration::ResolvedConfiguration) -> Option<Self> {
        let inputs = configuration.inputs.clone();
        let files: Vec<PathBuf> = inputs
            .bterm
            .documents
            .iter()
            .filter(|document| document.inline_origin.is_none())
            .map(|document| document.source.path.clone())
            .collect();
        (!files.is_empty()).then(|| {
            Self::new(files, move || {
                let now = inputs.reload().and_then(|inputs| inputs.resolve());
                now.map(|now| now.native.shaders)
                    .map_err(|error| error.to_string())
            })
        })
    }

    /// Starts watching, once. `changed` is called when there is something to take.
    pub fn start(&mut self, changed: impl Fn() + Send + 'static) {
        let Some(mut read) = self.read.take() else {
            return;
        };
        let news = Arc::clone(&self.news);
        self.watch = FileWatch::new(&self.files, move || {
            let now = read();
            *news.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
            changed();
        });
    }

    pub fn take(&self) -> Option<Result<ShaderConfiguration, String>> {
        self.news
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}
