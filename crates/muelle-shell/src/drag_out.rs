//! Outbound OLE file drag-and-drop (`CF_HDROP` via `IDataObject` + `IDropSource` + `DoDragDrop`).
//!
//! Enables dragging one or more local file paths out of SoupDock's Dynamic Island File Shelf
//! into File Explorer, VS Code, browsers, or any standard Windows drop target.

use std::{ffi::OsStr, mem::size_of, os::windows::ffi::OsStrExt, path::Path, ptr};

use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
            E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, GlobalFree, HGLOBAL, POINT, S_OK,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL,
            },
            Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE,
                DoDragDrop, IDropSource, IDropSource_Impl,
            },
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{DROPFILES, SHCreateStdEnumFmtEtc},
    },
    core::{BOOL, Error, HRESULT, Ref, Result, implement},
};

/// Builds a Windows `DROPFILES` byte buffer (UTF-16, double-null terminated) suitable
/// for placing into a `TYMED_HGLOBAL` `CF_HDROP` storage medium.
pub fn build_dropfiles_bytes(paths: &[String]) -> Vec<u8> {
    let header_size = size_of::<DROPFILES>();
    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };

    let mut wide: Vec<u16> = Vec::new();
    for path in paths {
        if path.is_empty() {
            continue;
        }
        wide.extend(OsStr::new(path).encode_wide());
        wide.push(0);
    }
    // Double-null terminator (or at least two NULs if empty).
    if wide.is_empty() {
        wide.push(0);
    }
    wide.push(0);

    let mut out = Vec::with_capacity(header_size + wide.len() * 2);
    // SAFETY: `DROPFILES` is a plain-old-data C struct with no padding invariants violated on read.
    let header_bytes =
        unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), header_size) };
    out.extend_from_slice(header_bytes);
    for unit in wide {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn cf_hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn matches_hdrop(format: *const FORMATETC) -> bool {
    if format.is_null() {
        return false;
    }
    // SAFETY: Caller passes a valid `FORMATETC` pointer from COM.
    let fmt = unsafe { &*format };
    fmt.cfFormat == CF_HDROP.0
        && (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0
        && fmt.dwAspect == DVASPECT_CONTENT.0
        && fmt.lindex == -1
}

#[implement(IDataObject)]
struct FileDataObject {
    dropfiles: Vec<u8>,
}

impl FileDataObject {
    fn new(paths: &[String]) -> Self {
        Self {
            dropfiles: build_dropfiles_bytes(paths),
        }
    }

    fn alloc_hglobal(&self) -> Result<HGLOBAL> {
        // SAFETY: Allocates movable global memory and copies our `DROPFILES` buffer into it.
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, self.dropfiles.len())?;
            let dst = GlobalLock(hglobal);
            if dst.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return Err(Error::from(E_OUTOFMEMORY));
            }
            ptr::copy_nonoverlapping(
                self.dropfiles.as_ptr(),
                dst.cast::<u8>(),
                self.dropfiles.len(),
            );
            let _ = GlobalUnlock(hglobal);
            Ok(hglobal)
        }
    }
}

impl IDataObject_Impl for FileDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(Error::from(E_POINTER));
        }
        if !matches_hdrop(pformatetcin) {
            return Err(Error::from(DV_E_FORMATETC));
        }
        let hglobal = self.alloc_hglobal()?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _pformatetc: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> Result<()> {
        Err(Error::from(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_POINTER;
        }
        if matches_hdrop(pformatetc) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            // SAFETY: Caller provides a writable `FORMATETC` out-pointer.
            unsafe {
                (*pformatetcout).ptd = ptr::null_mut();
            }
        }
        windows::Win32::Foundation::DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> Result<()> {
        Err(Error::from(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(Error::from(E_NOTIMPL));
        }
        let formats = [cf_hdrop_format()];
        // SAFETY: Standard Shell enumerator copies the provided `FORMATETC` slice.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        Err(Error::from(E_NOTIMPL))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> Result<()> {
        Err(Error::from(E_NOTIMPL))
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(Error::from(E_NOTIMPL))
    }
}

#[implement(IDropSource)]
struct FileDropSource;

impl IDropSource_Impl for FileDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Starts a synchronous Win32 OLE file drag operation on the calling STA thread.
///
/// Must be called on the UI thread (after `OleInitialize`) and **outside** any active
/// `RefCell` borrows because `DoDragDrop` pumps a nested Win32 modal message loop.
pub fn start_file_drag(paths: &[String]) -> DROPEFFECT {
    let existing: Vec<String> = paths
        .iter()
        .filter(|path| !path.is_empty() && Path::new(path).exists())
        .cloned()
        .collect();
    if existing.is_empty() {
        return DROPEFFECT_NONE;
    }

    let data: IDataObject = FileDataObject::new(&existing).into();
    let source: IDropSource = FileDropSource.into();
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: Runs on the STA UI thread with valid COM `IDataObject` and `IDropSource`.
    let hr = unsafe {
        DoDragDrop(
            &data,
            &source,
            DROPEFFECT_COPY | DROPEFFECT_LINK,
            &mut effect,
        )
    };
    if hr == DRAGDROP_S_DROP {
        effect
    } else {
        DROPEFFECT_NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropfiles_buffer_encodes_utf16_double_null_paths() {
        let paths = vec![
            r"C:\Users\demo\report.pdf".to_owned(),
            r"D:\Photos\ảnh đẹp.png".to_owned(),
        ];
        let bytes = build_dropfiles_bytes(&paths);
        let header_size = size_of::<DROPFILES>();
        assert!(bytes.len() > header_size);

        let header = unsafe { ptr::read_unaligned(bytes.as_ptr().cast::<DROPFILES>()) };
        let p_files = header.pFiles;
        let f_wide = header.fWide;
        assert_eq!(p_files as usize, header_size);
        assert_eq!(f_wide.0, 1);

        let payload = &bytes[header_size..];
        assert_eq!(payload.len() % 2, 0);
        let units: Vec<u16> = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        // Must end with double-null terminator.
        assert!(units.len() >= 2);
        assert_eq!(units[units.len() - 2..], [0, 0]);

        let decoded: Vec<String> = units[..units.len() - 1]
            .split(|&unit| unit == 0)
            .filter(|part| !part.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(decoded, paths);
    }

    #[test]
    fn dropfiles_buffer_handles_empty_list_safely() {
        let bytes = build_dropfiles_bytes(&[]);
        let header_size = size_of::<DROPFILES>();
        assert_eq!(bytes.len(), header_size + 4);
        assert_eq!(&bytes[header_size..], &[0, 0, 0, 0]);
    }
}
