//! Filling an image's rows on several threads.

use std::io::Result;

/// Fills the rows of a band from the given row on, asking the callback between rows whether to
/// go on.
type Fill<'a> = dyn Fn(usize, &mut [u8], &mut dyn FnMut() -> Result<()>) -> Result<()> + Sync + 'a;

/// The least `work` (pixels read, about) worth starting threads for: it takes a thread
/// about a tenth of a millisecond to get going, and one core about two milliseconds for this
/// much.
#[cfg(feature = "threads")]
const MIN_WORK: u64 = 400_000;

/// Most threads used, the calling one included. Images may be resampled side by side, and past
/// this many memory is what limits them.
#[cfg(feature = "threads")]
const MAX_THREADS: usize = 8;

/// Rows filled between looks for the next band: few enough that the threads finish together and
/// a cancelled call returns at once.
#[cfg(feature = "threads")]
const BAND_ROWS: usize = 8;

/// Fill `rows` (each `row_len` bytes) with `fill`, on several threads if `work` is worth it.
/// Only the calling thread runs `check`; its error stops the others.
pub(super) fn run(
    rows: &mut [u8],
    row_len: usize,
    work: u64,
    fill: &Fill<'_>,
    check: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    #[cfg(feature = "threads")]
    if work >= MIN_WORK {
        // Only drawing on a terminal resamples, which no simulation does.
        // simulation-safe: so none reaches this; and the count never shows.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        return run_on(cores.min(MAX_THREADS), rows, row_len, fill, check);
    }
    #[cfg(not(feature = "threads"))]
    let _ = (row_len, work);
    fill(0, rows, check)
}

#[cfg(feature = "threads")]
fn run_on(
    threads: usize,
    rows: &mut [u8],
    row_len: usize,
    fill: &Fill<'_>,
    check: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    // The operating system's threads, also where switchy's are simulated: these only compute, and
    // who fills which band never shows. (Simulated ones cannot report that they did not start.)
    // simulation-safe: only stops the threads below early, for the calling thread's error.
    use std::sync::atomic::{AtomicBool, Ordering};
    // simulation-safe: held only to take the next band, and only by the threads below.
    use std::sync::{Mutex, PoisonError};
    // simulation-safe: they end within this call, and only the calling thread runs `check`.
    use std::thread;

    let helpers = threads.min(rows.len().div_ceil(row_len * BAND_ROWS)) - 1;
    if helpers == 0 {
        return fill(0, rows, check);
    }
    let bands = Mutex::new(rows.chunks_mut(row_len * BAND_ROWS).enumerate());
    let next = || bands.lock().unwrap_or_else(PoisonError::into_inner).next();
    // Taken before the others start, so this thread always asks `check` while they work.
    let mut own = next();
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..helpers {
            let help = || {
                let mut check = || {
                    if stopped.load(Ordering::Relaxed) {
                        Err(super::interrupted())
                    } else {
                        Ok(())
                    }
                };
                while let Some((n, band)) = next() {
                    if fill(n * BAND_ROWS, band, &mut check).is_err() {
                        break;
                    }
                }
            };
            // A thread that cannot start leaves its share to the others.
            let _ = thread::Builder::new()
                .name("raster-band".to_owned())
                .spawn_scoped(scope, help);
        }
        while let Some((n, band)) = own {
            if let Err(error) = fill(n * BAND_ROWS, band, check) {
                stopped.store(true, Ordering::Relaxed);
                return Err(error);
            }
            own = next();
        }
        Ok(())
    })
}

#[cfg(all(test, feature = "threads"))]
mod tests {
    use super::*;

    #[test]
    fn any_number_of_threads_fills_the_same_rows() {
        for rows in [1, 7, 8, 9, 100] {
            for threads in [1, 2, 7, 32] {
                let mut out = vec![0; rows * 3];
                let fill =
                    |first: usize, band: &mut [u8], check: &mut dyn FnMut() -> Result<()>| {
                        for (y, row) in (first..).zip(band.as_chunks_mut::<3>().0) {
                            check()?;
                            *row = [1, y as u8, 2];
                        }
                        Ok(())
                    };
                run_on(threads, &mut out, 3, &fill, &mut || Ok(())).unwrap();
                let expected: Vec<u8> = (0..rows).flat_map(|y| [1, y as u8, 2]).collect();
                assert_eq!(out, expected, "{rows} rows on {threads} threads");
            }
        }
    }

    #[test]
    fn an_error_of_the_calling_thread_stops_them_all() {
        let mut out = vec![0; 1 << 12];
        let mut asked = 0;
        let fill = |_: usize, band: &mut [u8], check: &mut dyn FnMut() -> Result<()>| {
            for _ in band {
                check()?;
                std::thread::yield_now();
            }
            Ok(())
        };
        let error = run_on(4, &mut out, 1, &fill, &mut || {
            asked += 1;
            Err(super::super::interrupted())
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(asked, 1, "the callback is not asked again");
    }
}
