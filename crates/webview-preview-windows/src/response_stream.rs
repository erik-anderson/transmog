//! Read-only `WebView2` response streams. Keep one shared snapshot even on
//! reload, with a 64-bit cursor for each request and clone.
use std::sync::{Arc, Mutex, MutexGuard};
use windows::Win32::{
    Foundation::{
        E_POINTER, S_FALSE, S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_WRITEFAULT,
    },
    System::Com::{
        ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC,
        STGTY_STREAM, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
    },
};
use windows_core::{HRESULT, Ref, Result};

// These lints fire in the windows-core macro's generated interface conversions.
#[expect(clippy::ref_as_ptr, clippy::inline_always)]
mod interface {
    use super::{Arc, IStream, Mutex};
    use windows_core::implement;

    #[implement(IStream)]
    pub(super) struct ResponseStream {
        pub(super) bytes: Arc<[u8]>,
        pub(super) position: Mutex<u64>,
    }
}
use interface::{ResponseStream, ResponseStream_Impl};

pub(super) fn open(bytes: Arc<[u8]>) -> IStream {
    ResponseStream {
        bytes,
        position: Mutex::new(0),
    }
    .into()
}

impl ResponseStream {
    fn cursor(&self) -> MutexGuard<'_, u64> {
        self.position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take(&self, requested: u64) -> &[u8] {
        let mut position = self.cursor();
        let Some(bytes) = usize::try_from(*position)
            .ok()
            .and_then(|start| self.bytes.get(start..))
        else {
            return &[];
        };
        let size = bytes
            .len()
            .min(usize::try_from(requested).unwrap_or(usize::MAX));
        *position += size as u64;
        &bytes[..size]
    }
}

impl ISequentialStream_Impl for ResponseStream_Impl {
    fn Read(&self, target: *mut std::ffi::c_void, size: u32, read: *mut u32) -> HRESULT {
        if target.is_null() && size != 0 {
            return E_POINTER;
        }
        let bytes = self.take(u64::from(size));
        let count = u32::try_from(bytes.len()).expect("bounded by the requested read");
        // SAFETY: COM supplies a writable buffer of size bytes and an optional
        // count slot. A zero-byte read may have a null buffer.
        unsafe {
            if count != 0 {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast(), bytes.len());
            }
            if !read.is_null() {
                read.write(count);
            }
        }
        if count == size { S_OK } else { S_FALSE }
    }

    fn Write(&self, _: *const std::ffi::c_void, _: u32, written: *mut u32) -> HRESULT {
        if !written.is_null() {
            // SAFETY: COM supplies an optional writable count slot.
            unsafe { written.write(0) };
        }
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for ResponseStream_Impl {
    fn Seek(&self, offset: i64, origin: STREAM_SEEK, result: *mut u64) -> Result<()> {
        let mut position = self.cursor();
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *position,
            STREAM_SEEK_END => self.bytes.len() as u64,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        *position = base
            .checked_add_signed(offset)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        if !result.is_null() {
            // SAFETY: COM supplies an optional writable position slot.
            unsafe { result.write(*position) };
        }
        Ok(())
    }

    fn Stat(&self, result: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        if result.is_null() {
            return Err(E_POINTER.into());
        }
        let stat = STATSTG {
            r#type: u32::try_from(STGTY_STREAM.0).expect("positive stream type"),
            cbSize: self.bytes.len() as u64,
            ..Default::default()
        };
        // SAFETY: COM supplied space for a STATSTG. No name is allocated.
        unsafe { result.write(stat) };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        Ok(ResponseStream {
            bytes: self.bytes.clone(),
            position: Mutex::new(*self.cursor()),
        }
        .into())
    }

    fn CopyTo(
        &self,
        target: Ref<IStream>,
        count: u64,
        read: *mut u64,
        written: *mut u64,
    ) -> Result<()> {
        let target = target.ok()?;
        let mut total = 0;
        let mut sent = 0;
        while total < count {
            // Release the cursor before calling foreign code.
            let chunk = self.take((count - total).min(64 * 1024));
            if chunk.is_empty() {
                break;
            }
            let size = u32::try_from(chunk.len()).expect("bounded chunk");
            let mut n = 0;
            // SAFETY: This stream owns the slice, and the output count lives
            // through this synchronous call to the destination stream.
            let status = unsafe { target.Write(chunk.as_ptr().cast(), size, Some(&raw mut n)) };
            total += u64::from(size);
            sent += u64::from(n);
            status.ok()?;
            if n != size {
                return Err(STG_E_WRITEFAULT.into());
            }
        }
        // SAFETY: Both count pointers are optional COM output slots.
        unsafe {
            if !read.is_null() {
                read.write(total);
            }
            if !written.is_null() {
                written.write(sent);
            }
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::STATFLAG_NONAME;

    fn read(stream: &IStream) -> Vec<u8> {
        let mut output = [0_u8; 3];
        let mut count = 0;
        // SAFETY: The buffer holds three bytes and the count is writable.
        unsafe {
            stream
                .Read(output.as_mut_ptr().cast(), 3, Some(&raw mut count))
                .ok()
                .unwrap();
        }
        output[..usize::try_from(count).unwrap()].to_vec()
    }

    #[test]
    fn reload_and_clones_share_immutable_bytes_with_independent_large_offsets() {
        let mut bytes: Arc<[u8]> = Arc::from([0, 254, 255]);
        let first = open(bytes.clone());
        let second = open(bytes.clone());
        assert_eq!(Arc::strong_count(&bytes), 3);
        Arc::make_mut(&mut bytes).fill(9);
        drop(bytes);
        let mut stat = STATSTG::default();
        let mut cursor = 0;
        // SAFETY: All interfaces remain alive. Stat and Seek write to local slots.
        unsafe {
            first.Stat(&raw mut stat, STATFLAG_NONAME).unwrap();
            assert_eq!(stat.cbSize, 3);
            first.Seek(-2, STREAM_SEEK_END, None).unwrap();
            let copy = first.Clone().unwrap();
            assert_eq!(read(&first), [254, 255]);
            assert_eq!(read(&first), [] as [u8; 0]);
            assert_eq!(read(&copy), [254, 255]);
            first
                .Seek(1_i64 << 33, STREAM_SEEK_SET, Some(&raw mut cursor))
                .unwrap();
            assert_eq!(cursor, 1 << 33);
            assert_eq!(read(&first), [] as [u8; 0]);
            assert!(first.Seek(-4, STREAM_SEEK_END, None).is_err());
            assert!(first.SetSize(0).is_err());
            first.Seek(0, STREAM_SEEK_SET, None).unwrap();
        }
        assert_eq!(read(&first), [0, 254, 255]);
        assert_eq!(read(&second), [0, 254, 255]);
        assert_eq!(read(&open(Arc::from([]))), [] as [u8; 0]);
    }
}
