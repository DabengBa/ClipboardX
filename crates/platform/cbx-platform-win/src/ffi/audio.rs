//! Low-level WinMM `waveOut` PCM feedback audio lease with 15-second idle release,
//! automatic output-device change detection, and 12 ms cold-endpoint silent lead-in.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Duration;

use cbx_model::SoundCue;
use cbx_platform_shared::{AUDIO_CUE_SAMPLE_RATE_HZ, sound_cue_pcm_bytes};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use crate::ffi::win32_hwnd::OwnedHandle;

const WAVE_MAPPER: u32 = u32::MAX;
const WAVE_FORMAT_PCM: u16 = 1;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const WHDR_DONE: u32 = 0x0000_0001;
const WHDR_PREPARED: u32 = 0x0000_0002;
const MMSYSERR_NOERROR: u32 = 0;
#[cfg(test)]
const WAVERR_STILLPLAYING: u32 = 33;
const AUDIO_DEVICE_IDLE_LEASE: Duration = Duration::from_secs(15);
/// 12 ms silent lead-in (16-bit mono PCM) warming cold Bluetooth/USB DAC endpoints.
const AUDIO_LEAD_IN_SILENCE_BYTES: usize = ((AUDIO_CUE_SAMPLE_RATE_HZ as usize) * 12 / 1000) * 2;

/// Teardown safety decision after attempting to unprepare an in-flight WinMM `WaveHdr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaveBufferTeardownDisposition {
    /// Driver finished and cleared `WHDR_PREPARED`, so both header and PCM bytes can be freed.
    SafeToFree,
    /// Driver still holds DMA pointers (`WAVERR_STILLPLAYING` or `WHDR_PREPARED` stuck);
    /// keep heap allocations pinned and retire the device lease to avoid use-after-free UB.
    RetainPinnedAndInvalidateLease,
}

const fn evaluate_wave_unprepare_disposition(
    unprepare_rc: u32,
    flags_after: u32,
) -> WaveBufferTeardownDisposition {
    if unprepare_rc == MMSYSERR_NOERROR && (flags_after & WHDR_PREPARED) == 0 {
        WaveBufferTeardownDisposition::SafeToFree
    } else {
        WaveBufferTeardownDisposition::RetainPinnedAndInvalidateLease
    }
}

/// Heap-pinned WinMM `WaveHdr` and backing PCM buffer whose addresses remain stable
/// even if the driver delays completion beyond a stack frame return.
struct PreparedWaveBuffer {
    hdr: Box<WaveHdr>,
    _pcm: Box<[u8]>,
}

impl PreparedWaveBuffer {
    fn from_vec(pcm_vec: Vec<u8>) -> Option<Self> {
        let buf_len = u32::try_from(pcm_vec.len()).ok()?;
        let mut pcm = pcm_vec.into_boxed_slice();
        let hdr = Box::new(WaveHdr {
            lp_data: pcm.as_mut_ptr(),
            dw_buffer_length: buf_len,
            dw_bytes_recorded: 0,
            dw_user: 0,
            dw_flags: 0,
            dw_loops: 0,
            lp_next: ptr::null_mut(),
            reserved: 0,
        });
        Some(Self { hdr, _pcm: pcm })
    }
}

#[repr(C, packed)]
pub(crate) struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C)]
pub(crate) struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct WaveOutCapsW {
    w_mid: u16,
    w_pid: u16,
    v_driver_version: u32,
    sz_pname: [u16; 32],
    dw_formats: u32,
    w_channels: u16,
    w_reserved1: u16,
    dw_support: u32,
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutGetNumDevs() -> u32;
    fn waveOutGetDevCapsW(u_device_id: usize, pwoc: *mut WaveOutCapsW, cbwoc: u32) -> u32;
    fn waveOutOpen(
        phwo: *mut *mut c_void,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: *mut c_void) -> u32;
    fn waveOutClose(hwo: *mut c_void) -> u32;
}

fn current_output_device_fingerprint() -> u64 {
    let mut caps = WaveOutCapsW {
        w_mid: 0,
        w_pid: 0,
        v_driver_version: 0,
        sz_pname: [0u16; 32],
        dw_formats: 0,
        w_channels: 0,
        w_reserved1: 0,
        dw_support: 0,
    };
    // SAFETY: Read-only WinMM device count and default mapper capability queries.
    let count = unsafe { waveOutGetNumDevs() };
    // SAFETY: `caps` is stack-allocated and zero-initialized with exact `WaveOutCapsW` byte size.
    let rc = unsafe {
        waveOutGetDevCapsW(
            WAVE_MAPPER as usize,
            &mut caps,
            std::mem::size_of::<WaveOutCapsW>() as u32,
        )
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(count);
    if rc == MMSYSERR_NOERROR {
        for unit in caps.sz_pname {
            hash ^= u64::from(unit);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
            if unit == 0 {
                break;
            }
        }
    }
    hash
}

struct WaveOutLease {
    hwo: *mut c_void,
    done_event: OwnedHandle,
    device_fingerprint: u64,
    needs_lead_in: bool,
    has_stuck_buffer: bool,
}

impl WaveOutLease {
    fn open_default() -> Option<Self> {
        // SAFETY: Creates an unnamed auto-reset Win32 event closed automatically by `OwnedHandle`.
        let raw_event = unsafe { CreateEventW(None, false, false, None).ok()? };
        let done_event = OwnedHandle::from_raw(raw_event)?;
        let device_fingerprint = current_output_device_fingerprint();

        let sample_rate = AUDIO_CUE_SAMPLE_RATE_HZ;
        let wfx = WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: 1,
            n_samples_per_sec: sample_rate,
            n_avg_bytes_per_sec: sample_rate.saturating_mul(2),
            n_block_align: 2,
            w_bits_per_sample: 16,
            cb_size: 0,
        };

        let mut hwo: *mut c_void = ptr::null_mut();
        // SAFETY: `wfx` is a valid 18-byte `WAVE_FORMAT_PCM` descriptor and `done_event`
        // outlives `hwo` because `Drop` closes `hwo` before `done_event` drops.
        let rc = unsafe {
            waveOutOpen(
                &mut hwo,
                WAVE_MAPPER,
                &wfx,
                done_event.as_raw().0 as usize,
                0,
                CALLBACK_EVENT,
            )
        };
        if rc != MMSYSERR_NOERROR || hwo.is_null() {
            return None;
        }

        Some(Self {
            hwo,
            done_event,
            device_fingerprint,
            needs_lead_in: true,
            has_stuck_buffer: false,
        })
    }

    fn play_pcm_blocking(
        &mut self,
        pcm: &[u8],
        rx: &mpsc::Receiver<SoundCue>,
    ) -> Result<Option<SoundCue>, ()> {
        if pcm.is_empty() {
            return Ok(None);
        }
        let extra = if self.needs_lead_in {
            self.needs_lead_in = false;
            AUDIO_LEAD_IN_SILENCE_BYTES
        } else {
            0
        };
        let mut pcm_vec = Vec::with_capacity(extra.saturating_add(pcm.len()));
        if extra > 0 {
            pcm_vec.resize(extra, 0u8);
        }
        pcm_vec.extend_from_slice(pcm);

        let Some(mut prepared) = PreparedWaveBuffer::from_vec(pcm_vec) else {
            return Ok(None);
        };
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        let hdr_ptr: *mut WaveHdr = &mut *prepared.hdr;

        // SAFETY: Resets any stale `WOM_OPEN` signal before preparing and queuing heap-pinned
        // `prepared.hdr` and `prepared._pcm`. Both heap allocations remain untouched until
        // `waveOutUnprepareHeader` succeeds and clears `WHDR_PREPARED`; on a stalled driver
        // (`WAVERR_STILLPLAYING`), `prepared` is intentionally retained pinned instead of freed.
        unsafe {
            let _ = ResetEvent(self.done_event.as_raw());
            if waveOutPrepareHeader(self.hwo, hdr_ptr, hdr_size) != MMSYSERR_NOERROR {
                return Err(());
            }
            let write_rc = waveOutWrite(self.hwo, hdr_ptr, hdr_size);
            if write_rc != MMSYSERR_NOERROR {
                let unprep_rc = waveOutUnprepareHeader(self.hwo, hdr_ptr, hdr_size);
                let flags_after = ptr::read_volatile(&(*hdr_ptr).dw_flags);
                if evaluate_wave_unprepare_disposition(unprep_rc, flags_after)
                    != WaveBufferTeardownDisposition::SafeToFree
                {
                    self.has_stuck_buffer = true;
                    std::mem::forget(prepared);
                }
                return Err(());
            }

            let mut preempted_cue: Option<SoundCue> = None;
            for _ in 0..16 {
                let flags = ptr::read_volatile(&(*hdr_ptr).dw_flags);
                if (flags & WHDR_DONE) != 0 {
                    break;
                }
                if let Ok(mut newer) = rx.try_recv() {
                    while let Ok(latest) = rx.try_recv() {
                        newer = latest;
                    }
                    preempted_cue = Some(newer);
                    let _ = waveOutReset(self.hwo);
                    break;
                }
                let _ = WaitForSingleObject(self.done_event.as_raw(), 30);
            }

            if (ptr::read_volatile(&(*hdr_ptr).dw_flags) & WHDR_DONE) == 0 {
                let _ = waveOutReset(self.hwo);
            }

            let mut disposition = WaveBufferTeardownDisposition::RetainPinnedAndInvalidateLease;
            for _ in 0..8 {
                let flags = ptr::read_volatile(&(*hdr_ptr).dw_flags);
                if (flags & WHDR_PREPARED) == 0 {
                    disposition = WaveBufferTeardownDisposition::SafeToFree;
                    break;
                }
                let unprep_rc = waveOutUnprepareHeader(self.hwo, hdr_ptr, hdr_size);
                let flags_after = ptr::read_volatile(&(*hdr_ptr).dw_flags);
                disposition = evaluate_wave_unprepare_disposition(unprep_rc, flags_after);
                if disposition == WaveBufferTeardownDisposition::SafeToFree {
                    break;
                }
                let _ = waveOutReset(self.hwo);
                let _ = WaitForSingleObject(self.done_event.as_raw(), 20);
            }

            if disposition != WaveBufferTeardownDisposition::SafeToFree {
                tracing::warn!(
                    "WinMM audio driver kept WaveHdr prepared after reset; pinning buffer and retiring device lease"
                );
                self.has_stuck_buffer = true;
                std::mem::forget(prepared);
                return Err(());
            }

            Ok(preempted_cue)
        }
    }
}

impl Drop for WaveOutLease {
    fn drop(&mut self) {
        if !self.hwo.is_null() {
            if !self.has_stuck_buffer {
                // SAFETY: `self.hwo` was opened by `waveOutOpen` and has no prepared headers in flight.
                unsafe {
                    let _ = waveOutReset(self.hwo);
                    let _ = waveOutClose(self.hwo);
                }
            }
            self.hwo = ptr::null_mut();
        }
    }
}

fn audio_worker_loop(rx: mpsc::Receiver<SoundCue>) {
    let mut lease: Option<WaveOutLease> = None;
    let mut next_cue: Option<SoundCue> = None;

    loop {
        let mut cue = if let Some(pending) = next_cue.take() {
            pending
        } else if lease.is_some() {
            match rx.recv_timeout(AUDIO_DEVICE_IDLE_LEASE) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    lease = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            }
        };

        while let Ok(latest) = rx.try_recv() {
            cue = latest;
        }

        let current_fp = current_output_device_fingerprint();
        if lease
            .as_ref()
            .is_some_and(|active| active.device_fingerprint != current_fp)
        {
            lease = None;
        }
        if lease.is_none() {
            lease = WaveOutLease::open_default();
        }

        let pcm = sound_cue_pcm_bytes(cue);
        let mut retry_reopen = false;
        if let Some(active) = lease.as_mut() {
            match active.play_pcm_blocking(pcm, &rx) {
                Ok(preempted) => next_cue = preempted,
                Err(()) => retry_reopen = true,
            }
        }
        if retry_reopen {
            lease = WaveOutLease::open_default();
            if let Some(active) = lease.as_mut()
                && let Ok(preempted) = active.play_pcm_blocking(pcm, &rx)
            {
                next_cue = preempted;
            }
        }
    }
}

pub(crate) fn enqueue_sound_cue(cue: SoundCue) {
    static AUDIO_TX: OnceLock<Option<SyncSender<SoundCue>>> = OnceLock::new();
    let sender = AUDIO_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<SoundCue>(4);
        std::thread::Builder::new()
            .name("cbx-win-audio".to_owned())
            .spawn(move || audio_worker_loop(rx))
            .ok()
            .map(|_| tx)
    });
    if let Some(tx) = sender {
        let _ = tx.try_send(cue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counterexample_stuck_wave_header_is_retained_pinned_and_never_freed() {
        assert_eq!(
            evaluate_wave_unprepare_disposition(WAVERR_STILLPLAYING, WHDR_PREPARED),
            WaveBufferTeardownDisposition::RetainPinnedAndInvalidateLease
        );
        assert_eq!(
            evaluate_wave_unprepare_disposition(MMSYSERR_NOERROR, WHDR_PREPARED),
            WaveBufferTeardownDisposition::RetainPinnedAndInvalidateLease
        );
        assert_eq!(
            evaluate_wave_unprepare_disposition(MMSYSERR_NOERROR, WHDR_DONE),
            WaveBufferTeardownDisposition::SafeToFree
        );
    }

    #[test]
    fn property_wave_unprepare_only_allows_free_when_rc_ok_and_prepared_bit_clear() {
        for rc in [MMSYSERR_NOERROR, 1, 5, WAVERR_STILLPLAYING, u32::MAX] {
            for flags in [0u32, WHDR_DONE, WHDR_PREPARED, WHDR_DONE | WHDR_PREPARED] {
                let disp = evaluate_wave_unprepare_disposition(rc, flags);
                let expected = if rc == MMSYSERR_NOERROR && (flags & WHDR_PREPARED) == 0 {
                    WaveBufferTeardownDisposition::SafeToFree
                } else {
                    WaveBufferTeardownDisposition::RetainPinnedAndInvalidateLease
                };
                assert_eq!(disp, expected);
            }
        }
    }
}
