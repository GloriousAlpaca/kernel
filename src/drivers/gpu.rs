//! A virtio-gpu driver.
//!
//! For details on the device, see [GPU Device].
//!
//! [GPU Device]: https://docs.oasis-open.org/virtio/virtio/v1.4/virtio-v1.4.html#x1-4730007

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::mem::MaybeUninit;

use pci_types::InterruptLine;
use smallvec::SmallVec;
use virtio::{le32, le64};
use volatile::access::ReadOnly;
use volatile::{VolatileFieldAccess, VolatileRef};

use crate::config::VIRTIO_MAX_QUEUE_SIZE;
use crate::drivers::virtio::error::VirtioGpuInitError;
use crate::drivers::virtio::transport::UniCapsColl;
use crate::drivers::virtio::virtqueue::split::SplitVq;
use crate::drivers::virtio::virtqueue::{
	AvailBufferToken, BufferElem, BufferType, VirtQueue, Virtq,
};
use crate::drivers::{Driver, InterruptHandlerMap};
use crate::mm::device_alloc::DeviceAlloc;

const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;

/// Device configuration
#[doc(alias = "virtio_gpu_config")]
#[derive(VolatileFieldAccess)]
#[repr(C)]
pub struct Config {
	#[access(ReadOnly)]
	events_read: le32,
	events_clear: le32,
	num_scanouts: le32,
	num_capsets: le32,
	blob_alignment: le32,
}

#[doc(alias = "virtio_gpu_ctrl_hdr")]
#[repr(C)]
pub struct CtrlHeader {
	type_: le32,
	flags: le32,
	fence_id: le64,
	ctx_id: le32,
	ring_idx: u8,
	padding: [u8; 3],
}

#[allow(dead_code)]
#[doc(alias = "virtio_gpu_ctrl_type")]
#[repr(u32)]
enum CtrlType {
	// 2D commands
	#[doc(alias = "VIRTIO_GPU_CMD_GET_DISPLAY_INFO")]
	VirtioGpuCmdGetDisplayInfo = 0x0100,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_CREATE_2D")]
	VirtioGpuCmdResourceCreate2D = 0x0101,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_UNREF")]
	VirtioGpuCmdResourceUnref = 0x0102,
	#[doc(alias = "VIRTIO_GPU_CMD_SET_SCANOUT")]
	VirtioGpuCmdSetScanout = 0x0103,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_FLUSH")]
	VirtioGpuCmdResourceFlush = 0x0104,
	#[doc(alias = "VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D")]
	VirtioGpuCmdTransferToHost2D = 0x0105,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING")]
	VirtioGpuCmdResourceAttachBacking = 0x0106,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING")]
	VirtioGpuCmdResourceDetachBacking = 0x0107,
	#[doc(alias = "VIRTIO_GPU_CMD_GET_CAPSET_INFO")]
	VirtioGpuCmdGetCapsetInfo = 0x0108,
	#[doc(alias = "VIRTIO_GPU_CMD_GET_CAPSET")]
	VirtioGpuCmdGetCapset = 0x0109,
	#[doc(alias = "VIRTIO_GPU_CMD_GET_EDID")]
	VirtioGpuCmdGetEdid = 0x010a,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID")]
	VirtioGpuCmdResourceAssignUuid = 0x010b,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB")]
	VirtioGpuCmdResourceCreateBlob = 0x010c,
	#[doc(alias = "VIRTIO_GPU_CMD_SET_SCANOUT_BLOB")]
	VirtioGpuCmdSetScanoutBlob = 0x010d,

	// 3D commands
	#[doc(alias = "VIRTIO_GPU_CMD_CTX_CREATE")]
	VirtioGpuCmdCtxCreate = 0x0200,
	#[doc(alias = "VIRTIO_GPU_CMD_CTX_DESTROY")]
	VirtioGpuCmdCtxDestroy = 0x0201,
	#[doc(alias = "VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE")]
	VirtioGpuCmdCtxAttachResource = 0x0202,
	#[doc(alias = "VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE")]
	VirtioGpuCmdCtxDetachResource = 0x0203,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_CREATE_3D")]
	VirtioGpuCmdResourceCreate3D = 0x0204,
	#[doc(alias = "VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D")]
	VirtioGpuCmdTransferToHost3D = 0x0205,
	#[doc(alias = "VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D")]
	VirtioGpuCmdTransferFromHost3D = 0x0206,
	#[doc(alias = "VIRTIO_GPU_CMD_SUBMIT_3D")]
	VirtioGpuCmdSubmit3D = 0x0207,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB")]
	VirtioGpuCmdResourceMapBlob = 0x0208,
	#[doc(alias = "VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB")]
	VirtioGpuCmdResourceUnmapBlob = 0x0209,

	// Cursor commands
	#[doc(alias = "VIRTIO_GPU_CMD_UPDATE_CURSOR")]
	VirtioGpuCmdUpdateCursor = 0x0300,
	#[doc(alias = "VIRTIO_GPU_CMD_MOVE_CURSOR")]
	VirtioGpuCmdMoveCursor = 0x0301,

	// Success responses
	#[doc(alias = "VIRTIO_GPU_RESP_OK_NODATA")]
	VirtioGpuRespOkNoData = 0x1100,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_DISPLAY_INFO")]
	VirtioGpuRespOkDisplayInfo = 0x1101,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_CAPSET_INFO")]
	VirtioGpuRespOkCapsetInfo = 0x1102,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_CAPSET")]
	VirtioGpuRespOkCapset = 0x1103,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_EDID")]
	VirtioGpuRespOkEdid = 0x1104,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_RESOURCE_UUID")]
	VirtioGpuRespOkResourceUuid = 0x1105,
	#[doc(alias = "VIRTIO_GPU_RESP_OK_MAP_INFO")]
	VirtioGpuRespOkMapInfo = 0x1106,

	// Error responses
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_UNSPEC")]
	VirtioGpuRespErrUnspec = 0x1200,
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY")]
	VirtioGpuRespErrOutOfMemory = 0x1201,
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID")]
	VirtioGpuRespErrInvalidScanoutId = 0x1202,
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID")]
	VirtioGpuRespErrInvalidResourceId = 0x1203,
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID")]
	VirtioGpuRespErrInvalidContextId = 0x1204,
	#[doc(alias = "VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER")]
	VirtioGpuRespErrInvalidParameter = 0x1205,
}

#[allow(dead_code)]
#[doc(alias = "virtio_gpu_rect")]
#[repr(C)]
pub(crate) struct VirtioGpuRect {
	x: le32,
	y: le32,
	width: le32,
	height: le32,
}

#[allow(dead_code)]
#[doc(alias = "virtio_gpu_display_one")]
#[repr(C)]
struct VirtioGpuDisplayOne {
	r: VirtioGpuRect,
	enabled: le32,
	flags: le32,
}

#[allow(dead_code)]
#[doc(alias = "virtio_gpu_resp_display_info")]
#[repr(C)]
struct VirtioGpuRespDisplayInfo {
	hdr: CtrlHeader,
	pmodes: [VirtioGpuDisplayOne; VIRTIO_GPU_MAX_SCANOUTS],
}

#[allow(dead_code)]
pub(crate) struct VirtioGpuDriver {
	pub(super) dev_cfg: super::virtio::DevCfg<VirtioGpuDriver>,
	pub(super) caps_coll: UniCapsColl,
	pub(super) controlq: VirtQueue,
	pub(super) cursorq: VirtQueue,
}

impl super::virtio::VirtioDriver for VirtioGpuDriver {
	type Config = Config;
	type Error = VirtioGpuInitError;
	type DeviceFeatures = virtio::F;

	const MINIMAL_FEATURES: Self::DeviceFeatures = virtio::F::VERSION_1;
	const OPTIONAL_FEATURES: Self::DeviceFeatures = virtio::F::empty();

	fn init_dev(
		(mut caps_coll, dev_cfg_raw): (UniCapsColl, VolatileRef<'static, Self::Config, ReadOnly>),
		_handlers: &mut InterruptHandlerMap,
		_irq: Option<InterruptLine>,
	) -> Result<Self, (crate::drivers::virtio::error::VirtioError, UniCapsColl)> {
		let mut controlq: Option<VirtQueue> = None;
		let mut cursorq: Option<VirtQueue> = None;

		let dev_cfg = match caps_coll.init_caps(dev_cfg_raw, |caps_coll, dev_cfg| {
			controlq = Some(VirtQueue::Split(
				SplitVq::new(
					&mut caps_coll.com_cfg,
					&caps_coll.notif_cfg,
					VIRTIO_MAX_QUEUE_SIZE,
					0,
					virtio::F::from(dev_cfg.features),
				)
				.unwrap(),
			));
			cursorq = Some(VirtQueue::Split(
				SplitVq::new(
					&mut caps_coll.com_cfg,
					&caps_coll.notif_cfg,
					VIRTIO_MAX_QUEUE_SIZE,
					1,
					virtio::F::from(dev_cfg.features),
				)
				.unwrap(),
			));
			Ok(())
		}) {
			Ok(dev_cfg) => dev_cfg,
			Err(err) => return Err((err, caps_coll)),
		};
		let ctrl_payload = CtrlHeader {
			type_: le32::from_ne(CtrlType::VirtioGpuCmdGetDisplayInfo as u32),
			flags: le32::from_ne(0),
			fence_id: le64::from_ne(0),
			ctx_id: le32::from_ne(0),
			ring_idx: 0,
			padding: [0; 3],
		};
		let sendbox = Box::<CtrlHeader, _>::new_in(ctrl_payload, DeviceAlloc);
		let send = {
			let mut vec = SmallVec::new();
			vec.push(BufferElem::Sized(sendbox));
			vec
		};
		let recvbox = Box::<VirtioGpuRespDisplayInfo, _>::new_uninit_in(DeviceAlloc);
		let recv = {
			let mut vec = SmallVec::new();
			vec.push(BufferElem::Sized(recvbox));
			vec
		};
		let buffer_tkn = AvailBufferToken::new(send, recv).unwrap();
		let mut transfer_result = controlq
			.as_mut()
			.expect("ControlQ should have panicked during initialization")
			.dispatch_blocking(buffer_tkn, BufferType::Direct)
			.expect("Malformed Device Answer");
		let (dyn_headers, written_header_len) =
			transfer_result.used_recv_buff.pop_front_raw().unwrap();
		if written_header_len == core::mem::size_of::<VirtioGpuRespDisplayInfo>() {
			let headers = dyn_headers
				.downcast::<MaybeUninit<VirtioGpuRespDisplayInfo>>()
				.unwrap();
			//SAFETY:
			let headers = unsafe { headers.assume_init() };
			info!("VirtioGPU Answer: {:#06x}", headers.hdr.type_.to_ne());
		}
		Ok(Self {
			dev_cfg,
			caps_coll,
			controlq: controlq.unwrap(),
			cursorq: cursorq.unwrap(),
		})
	}
	#[cfg(feature = "pci")]
	fn no_dev_cfg_err(dev_id: u16) -> Self::Error {
		VirtioGpuInitError::NoDevCfg(dev_id)
	}
}

impl Driver for VirtioGpuDriver {
	fn get_name() -> &'static str {
		"virtio-gpu"
	}
}

pub mod error {
	use thiserror::Error;

	#[derive(Error, Debug, Copy, Clone)]
	pub enum VirtioGpuInitError {
		#[cfg(feature = "pci")]
		#[error(
			"Virtio gpu device driver failed, for device {0:x}, due to a missing or malformed device config!"
		)]
		NoDevCfg(u16),
		#[error("Virtio gpu failed, driver failed due unknown reason!")]
		Unknown,
	}
}
