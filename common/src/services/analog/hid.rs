//soup-bridge/hid.cpp
use std::ptr::NonNull;

#[repr(C)]
struct RawList {
    _private: [u8; 0],
}

#[repr(C)]
struct RawHid {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HidInfo {
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,

    //including report id
    pub input_len: u16,
    pub feature_len: u16,
    have_permission: i32,
}

impl HidInfo {
    pub fn have_permission(&self) -> bool {
        self.have_permission != 0
    }
}

extern "C" {
    fn io_hid_list_all() -> *mut RawList;
    fn io_hid_list_len(list: *const RawList) -> usize;
    fn io_hid_list_info(list: *const RawList, index: usize) -> HidInfo;
    fn io_hid_list_same_device(list: *const RawList, a: usize, b: usize) -> i32;
    fn io_hid_list_take(list: *mut RawList, index: usize) -> *mut RawHid;
    fn io_hid_list_free(list: *mut RawList);

    fn io_hid_send_feature(hid: *const RawHid, data: *const u8, len: usize) -> i32;
    fn io_hid_get_feature(hid: *const RawHid, out: *mut u8, capacity: usize) -> usize;
    fn io_hid_receive(hid: *mut RawHid, out: *mut u8, capacity: usize) -> usize;
    fn io_hid_cancel(hid: *mut RawHid);
    fn io_hid_free(hid: *mut RawHid);
}

//every hid node on the system
pub struct HidList {
    raw: NonNull<RawList>,
    len: usize,
}

impl HidList {
    pub fn all() -> Option<HidList> {
        let raw = NonNull::new(unsafe { io_hid_list_all() })?;
        let len = unsafe { io_hid_list_len(raw.as_ptr()) };

        Some(HidList { raw, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn info(&self, index: usize) -> HidInfo {
        assert!(index < self.len);

        unsafe { io_hid_list_info(self.raw.as_ptr(), index) }
    }

    pub fn same_device(&self, a: usize, b: usize) -> bool {
        assert!(a < self.len && b < self.len);

        unsafe { io_hid_list_same_device(self.raw.as_ptr(), a, b) != 0 }
    }

    //each index once
    pub fn take(&mut self, index: usize) -> Option<Hid> {
        assert!(index < self.len);

        NonNull::new(unsafe { io_hid_list_take(self.raw.as_ptr(), index) }).map(|raw| Hid { raw })
    }
}

impl Drop for HidList {
    fn drop(&mut self) {
        unsafe { io_hid_list_free(self.raw.as_ptr()) }
    }
}

pub struct Hid {
    raw: NonNull<RawHid>,
}

//one thread receives, others send features or cancel
unsafe impl Send for Hid {}
unsafe impl Sync for Hid {}

impl Hid {
    //report id first
    pub fn send_feature(&self, data: &[u8]) -> bool {
        unsafe { io_hid_send_feature(self.raw.as_ptr(), data.as_ptr(), data.len()) != 0 }
    }

    //report id first, 0 on failure
    pub fn get_feature(&self, out: &mut [u8]) -> usize {
        unsafe { io_hid_get_feature(self.raw.as_ptr(), out.as_mut_ptr(), out.len()) }
    }

    //blocks for one input report, report id first.. 0 when cancelled or unplugged
    pub fn receive(&self, out: &mut [u8]) -> usize {
        unsafe { io_hid_receive(self.raw.as_ptr(), out.as_mut_ptr(), out.len()) }
    }

    pub fn cancel(&self) {
        unsafe { io_hid_cancel(self.raw.as_ptr()) }
    }
}

impl Drop for Hid {
    fn drop(&mut self) {
        unsafe { io_hid_free(self.raw.as_ptr()) }
    }
}
