//! Configuring a window's surface while other threads use its device.
//!
//! wgpu configures a surface only while the device has nothing to do. It waits for that, but
//! does not look again when another thread gave the device work meanwhile (a start-screen
//! picture, an image, a shader): it then refuses, as if the device had not finished in time.
use wgpu::wgc::present::ConfigureSurfaceError;

/// How often to configure a surface whose device others keep giving work. Each time waits for
/// what there is.
const ATTEMPTS: u32 = 8;

/// Why a surface is configured as it was before.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Other threads gave the device work each time. Nothing is wrong: it can be configured
    /// later.
    Busy,
    /// The surface or its configuration is not valid.
    Invalid(String),
}

pub(crate) fn configure(
    surface: &wgpu::Surface<'_>,
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> Result<(), Refused> {
    until_idle(|| {
        let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(device, config);
        switchy_async::owned::block_on(errors.pop())
    })
}

/// Call `configure`, which gives what the device rejected, until no other thread got in its way.
fn until_idle(mut configure: impl FnMut() -> Option<wgpu::Error>) -> Result<(), Refused> {
    for _ in 0..ATTEMPTS {
        match configure() {
            None => return Ok(()),
            Some(error) if was_busy(&error) => {}
            Some(error) => return Err(Refused::Invalid(error.to_string())),
        }
    }
    Err(Refused::Busy)
}

/// Whether `error` is only that the device had work again after the wait.
fn was_busy(error: &wgpu::Error) -> bool {
    std::iter::successors(std::error::Error::source(error), |error| error.source()).any(|error| {
        matches!(
            error.downcast_ref(),
            Some(ConfigureSurfaceError::GpuWaitTimeout)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a device reports when configuring fails with `error`.
    fn rejected(error: ConfigureSurfaceError) -> wgpu::Error {
        wgpu::Error::Validation {
            description: error.to_string(),
            source: Box::new(wgpu::wgc::error::ContextError {
                fn_ident: "Surface::configure",
                source: Box::new(error),
                label: String::new(),
            }),
        }
    }

    #[test]
    fn work_of_other_threads_only_delays_a_surface() {
        let mut busy = 3;
        let configured = until_idle(|| {
            busy -= 1;
            (busy >= 0).then(|| rejected(ConfigureSurfaceError::GpuWaitTimeout))
        });
        assert_eq!(configured, Ok(()));
    }

    #[test]
    fn a_device_that_is_never_idle_does_not_hold_up_the_window_for_ever() {
        let mut attempts = 0;
        let configured = until_idle(|| {
            attempts += 1;
            Some(rejected(ConfigureSurfaceError::GpuWaitTimeout))
        });
        assert_eq!((configured, attempts), (Err(Refused::Busy), ATTEMPTS));
    }

    #[test]
    fn a_surface_that_cannot_be_is_refused_at_once() {
        let mut attempts = 0;
        let configured = until_idle(|| {
            attempts += 1;
            Some(rejected(ConfigureSurfaceError::ZeroArea))
        });
        assert!(matches!(configured, Err(Refused::Invalid(_))));
        assert_eq!(attempts, 1);
    }
}
