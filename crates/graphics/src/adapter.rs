use super::{Device, Options, Renderer};
use ash::vk;
use std::{
    env,
    ffi::{CStr, c_char, c_void},
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    process::Command,
    str::FromStr,
};

impl FromStr for Renderer {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "vulkan" => Ok(Self::Vulkan),
            "gles" => Ok(Self::Gles),
            "software" => Ok(Self::Software),
            _ => Err("expected auto|vulkan|gles|software"),
        }
    }
}

impl Renderer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::Gles => "gles",
            Self::Software => "software",
        }
    }
}

pub fn device_path(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl Options {
    pub fn configure(&self, command: &mut Command) {
        command.env("WINNERBOARD_RENDERER", self.renderer.name());
        if let Some(node) = &self.gpu {
            command.env("WINNERBOARD_GPU", node);
        } else {
            command.env_remove("WINNERBOARD_GPU");
        }
    }
}

fn node_id(path: &Path) -> Option<u64> {
    let metadata = path.symlink_metadata().ok()?;
    metadata
        .file_type()
        .is_char_device()
        .then(|| metadata.rdev())
}

pub(super) fn render_device(adapter: &wgpu::Adapter) -> Option<u64> {
    // The HAL guards keep the native handles alive. Only query driver-owned metadata.
    if let Some(vulkan) = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() } {
        let instance = vulkan.shared_instance();
        if instance.instance_api_version() < vk::API_VERSION_1_1
            || !vulkan
                .physical_device_capabilities()
                .supports_extension(ash::ext::physical_device_drm::NAME)
        {
            return None;
        }
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        unsafe {
            instance
                .raw_instance()
                .get_physical_device_properties2(vulkan.raw_physical_device(), &mut properties);
        }
        if drm.has_render == 0 {
            return None;
        }
        return Some(rustix::fs::makedev(
            drm.render_major.try_into().ok()?,
            drm.render_minor.try_into().ok()?,
        ));
    }
    let gles = unsafe { adapter.as_hal::<wgpu::hal::api::Gles>() }?;
    let context = gles.adapter_context();
    let egl = context.egl_instance()?;
    let display = context.raw_display()?;
    // EGL_EXT_device_query and EGL_EXT_device_drm_render_node.
    type QueryDisplay = unsafe extern "system" fn(*mut c_void, i32, *mut isize) -> u32;
    type QueryDevice = unsafe extern "system" fn(*mut c_void, i32) -> *const c_char;
    let display_attr = egl.get_proc_address("eglQueryDisplayAttribEXT")?;
    let device_string = egl.get_proc_address("eglQueryDeviceStringEXT")?;
    let path = unsafe {
        let mut device = 0;
        if std::mem::transmute::<extern "system" fn(), QueryDisplay>(display_attr)(
            display.as_ptr(),
            0x322C,
            &mut device,
        ) == 0
            || device == 0
        {
            return None;
        }
        let ptr = std::mem::transmute::<extern "system" fn(), QueryDevice>(device_string)(
            device as *mut c_void,
            0x3377,
        );
        if ptr.is_null() {
            return None;
        }
        CStr::from_ptr(ptr).to_str().ok()?
    };
    node_id(Path::new(path))
}

pub fn software(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "llvmpipe",
        "lavapipe",
        "softpipe",
        "swiftshader",
        "software rasterizer",
        "swrast",
    ]
    .iter()
    .any(|word| name.contains(word))
}

impl Device {
    pub fn client(label: &str) -> Option<Self> {
        let options = Options {
            renderer: env::var("WINNERBOARD_RENDERER")
                .map_or(Ok(Renderer::Auto), |s| s.parse())
                .ok()?,
            gpu: env::var_os("WINNERBOARD_GPU").map(Into::into),
        };
        Self::open(&options, label)
    }

    pub fn open(options: &Options, label: &str) -> Option<Self> {
        if options.renderer == Renderer::Software {
            return None;
        }
        let selected = match &options.gpu {
            Some(node) => {
                let Some(id) = node
                    .to_str()
                    .filter(|path| device_path(path, "/dev/dri/renderD"))
                    .and_then(|_| node_id(node))
                else {
                    eprintln!("{label}: requested GPU unavailable; using software");
                    return None;
                };
                Some(id)
            }
            None => None,
        };
        if options.renderer == Renderer::Auto
            && selected.is_none()
            && !fs::read_dir("/dev/dri")
                .into_iter()
                .flatten()
                .flatten()
                .any(|node| node.file_name().as_encoded_bytes().starts_with(b"renderD"))
            && !Path::new("/dev/nvidiactl").exists()
        {
            return None;
        }
        for (renderer, backends) in [
            (Renderer::Vulkan, wgpu::Backends::VULKAN),
            (Renderer::Gles, wgpu::Backends::GL),
        ] {
            if options.renderer == Renderer::Gles && renderer == Renderer::Vulkan {
                continue;
            }
            let attempt = std::panic::catch_unwind(|| {
                let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                    backends,
                    ..Default::default()
                });
                let mut adapters = instance.enumerate_adapters(backends);
                adapters.sort_by_key(|adapter| match adapter.get_info().device_type {
                    wgpu::DeviceType::IntegratedGpu => 0,
                    wgpu::DeviceType::DiscreteGpu => 1,
                    wgpu::DeviceType::VirtualGpu => 2,
                    wgpu::DeviceType::Other => 3,
                    wgpu::DeviceType::Cpu => 4,
                });
                for adapter in adapters {
                    let info = adapter.get_info();
                    let hardware =
                        info.device_type != wgpu::DeviceType::Cpu && !software(&info.name);
                    if (!hardware && renderer != options.renderer)
                        || selected.is_some() && render_device(&adapter) != selected
                    {
                        continue;
                    }
                    match Self::new(&instance, &adapter, renderer, info.name.clone(), hardware) {
                        Ok(device) => {
                            eprintln!(
                                "{label}: {} on {} ({})",
                                renderer.name(),
                                info.name,
                                if hardware { "GPU" } else { "software driver" }
                            );
                            return Ok(device);
                        }
                        Err(e) => {
                            eprintln!("{label}: {} on {} failed: {e}", renderer.name(), info.name)
                        }
                    }
                }
                Err(io::Error::other("no compatible adapter"))
            });
            match attempt {
                Ok(Ok(device)) => return Some(device),
                Ok(Err(error)) if options.renderer == renderer => {
                    eprintln!("{label}: {} unavailable: {error}", renderer.name())
                }
                Err(_) => eprintln!("{label}: {} initialization failed", renderer.name()),
                _ => {}
            }
        }
        eprintln!("{label}: using software rendering");
        None
    }
}
