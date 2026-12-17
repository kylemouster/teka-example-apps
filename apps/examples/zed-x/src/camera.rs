//! Camera discovery from the matched BSP's device tree and Argus.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Mode {
    #[serde(rename = "HD1200_60")]
    Hd1200At60,
    #[serde(rename = "HD1200_30")]
    Hd1200At30,
    #[serde(rename = "SVGA_120")]
    SvgaAt120,
    #[serde(rename = "SVGA_30")]
    SvgaAt30,
    #[serde(rename = "HD1200_15")]
    Hd1200At15,
}

impl Mode {
    /// Highest resolution first, then the highest rate.
    pub const HARDWARE: [Self; 3] = [Self::Hd1200At60, Self::Hd1200At30, Self::SvgaAt120];
    /// Rates the Orin Nano's CPU encoder sustains; the service bounds the total.
    pub const SOFTWARE: [Self; 3] = [Self::Hd1200At30, Self::Hd1200At15, Self::SvgaAt30];

    pub fn size(self) -> (u32, u32) {
        match self {
            Self::Hd1200At60 | Self::Hd1200At30 | Self::Hd1200At15 => (1920, 1200),
            Self::SvgaAt120 | Self::SvgaAt30 => (960, 600),
        }
    }

    /// The Mini's shared frame sync drives these modes, so cameras cannot mix their rates.
    pub fn frame_synced(self) -> bool {
        matches!(self, Self::Hd1200At60 | Self::Hd1200At30 | Self::Hd1200At15)
    }

    pub fn fps(self) -> u32 {
        match self {
            Self::Hd1200At60 => 60,
            Self::Hd1200At30 | Self::SvgaAt30 => 30,
            Self::Hd1200At15 => 15,
            Self::SvgaAt120 => 120,
        }
    }
}

/// A sensor mode as Argus enumerates it.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct ArgusMode {
    pub width: u32,
    pub height: u32,
    pub min_fps: u32,
    pub max_fps: u32,
}

#[derive(Debug, Deserialize)]
pub struct ArgusSensor {
    pub guid: u32,
    pub modes: Vec<ArgusMode>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Camera {
    pub id: String,
    pub label: String,
    pub model: String,
    pub sensor: &'static str,
    pub port: u32,
    pub feeds: Vec<Feed>,
    pub modes: Vec<Mode>,
}

impl Camera {
    pub fn detected(&self) -> bool {
        self.feeds.iter().all(|feed| feed.detected)
    }

    /// Keep the candidate modes Argus offers on every feed.
    pub fn set_modes(&mut self, sensors: &[ArgusSensor], candidates: &[Mode]) {
        let offered = |feed: &Feed, mode: Mode| {
            let (width, height) = mode.size();
            sensors
                .iter()
                .filter(|sensor| sensor.guid == feed.guid)
                .flat_map(|sensor| &sensor.modes)
                .any(|argus| {
                    (argus.width, argus.height) == (width, height)
                        && (argus.min_fps..=argus.max_fps).contains(&mode.fps())
                })
        };
        self.modes = candidates
            .iter()
            .copied()
            .filter(|&mode| self.feeds.iter().all(|feed| offered(feed, mode)))
            .collect();
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Feed {
    pub name: &'static str,
    /// The device tree's camera-platform module, which Argus reports as its GUID.
    pub guid: u32,
    pub detected: bool,
}

pub struct Sysfs {
    pub device_tree: PathBuf,
    pub video: PathBuf,
    pub i2c: PathBuf,
}

impl Default for Sysfs {
    fn default() -> Self {
        Self {
            device_tree: "/sys/firmware/devicetree/base".into(),
            video: "/sys/class/video4linux".into(),
            i2c: "/sys/bus/i2c/devices".into(),
        }
    }
}

const SYSFS_DEVICE_TREE: &str = "/sys/firmware/devicetree/base";

fn display_name(model: &str) -> &'static str {
    match model {
        "zed-x" => "ZED X",
        "zed-x-mini" => "ZED X Mini",
        "zed-x-nano" => "ZED X Nano",
        "zed-x-one-gs" => "ZED X One GS/S",
        "zed-x-one-4k" => "ZED X One 4K",
        _ => "Unknown camera",
    }
}

fn sensor_name(model: &str) -> &'static str {
    match model {
        "zed-x" | "zed-x-mini" | "zed-x-nano" | "zed-x-one-gs" => "AR0234",
        "zed-x-one-4k" => "IMX678",
        _ => "Unknown sensor",
    }
}

fn children(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

fn read_string(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(text.trim_end_matches(['\0', '\n']).to_owned())
}

fn read_cell(path: &Path) -> Result<u32> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let cell = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: expected one cell", path.display()))?;
    Ok(u32::from_be_bytes(cell))
}

/// Sensors with a capture node, by canonical device-tree path, to the node's sysfs directory.
fn bound_sensors(sys: &Sysfs) -> Result<BTreeMap<PathBuf, PathBuf>> {
    let mut bound = BTreeMap::new();
    for node in children(&sys.video)? {
        let Ok(name) = read_string(&node.join("name")) else {
            continue;
        };
        // Tegra names capture nodes "vi-output, <driver> <i2c device>".
        let Some(device) = name
            .strip_prefix("vi-output, ")
            .and_then(|rest| rest.split_whitespace().nth(1))
        else {
            continue;
        };
        if let Ok(sensor) = sys.i2c.join(device).join("of_node").canonicalize() {
            bound.insert(sensor, node);
        }
    }
    Ok(bound)
}

/// The stereo model the driver read from the camera.
fn reported_model(video: &Path) -> Option<&'static str> {
    let read = |name| read_string(&video.join("zed_info").join(name)).ok();
    let serial = read("serial")?.parse::<u32>().ok()?;
    let marker = read("model_id")?.parse::<u8>().ok()?;
    match (serial / 10_000_000, marker) {
        (_, 8) | (9, 0) => Some("zed-x-nano"),
        (5, 0 | 2..=4) => Some("zed-x-mini"),
        (4, 0) | (_, 2..=4) => Some("zed-x"),
        _ => None,
    }
}

/// Cameras on the Mini's connectors, without their Argus modes.
pub fn discover(sys: &Sysfs) -> Result<Vec<Camera>> {
    let bound = bound_sensors(sys)?;
    // Argus GUID and capture node by feed index, for each connector's candidate families.
    let mut candidates = BTreeMap::<(u32, String), BTreeMap<u32, (u32, Option<PathBuf>)>>::new();
    for module in children(&sys.device_tree.join("tegra-camera-platform/modules"))? {
        let Some(guid) = module
            .file_name()
            .and_then(|name| name.to_str()?.strip_prefix("module"))
            .and_then(|index| u32::from_str_radix(index, 16).ok())
        else {
            continue;
        };
        let reference = read_string(&module.join("drivernode0/sysfs-device-tree"))?;
        let relative = reference
            .strip_prefix(SYSFS_DEVICE_TREE)
            .with_context(|| format!("{}: sensor outside the device tree", module.display()))?;
        let sensor = sys.device_tree.join(relative.trim_start_matches('/'));
        let link = read_cell(&sensor.join("teka,link"))?;
        let stream = read_cell(&sensor.join("teka,stream"))?;
        let serializer = children(sensor.parent().context("sensor has no bus")?)?
            .into_iter()
            .find(|node| read_cell(&node.join("phandle")).is_ok_and(|handle| handle == link))
            .with_context(|| format!("{}: missing camera serializer", sensor.display()))?;
        let port = read_cell(&serializer.join("teka,port"))?;
        let model = read_string(&serializer.join("teka,model"))?;
        let video = sensor
            .canonicalize()
            .ok()
            .and_then(|path| bound.get(&path).cloned());
        candidates
            .entry((port, model))
            .or_default()
            .insert(stream, (guid, video));
    }

    let mut cameras = BTreeMap::<u32, Camera>::new();
    for ((port, mut model), feeds) in candidates {
        if feeds.values().all(|(_, video)| video.is_none()) {
            continue;
        }
        if model == "zed-x" {
            let reported = feeds
                .values()
                .find_map(|(_, video)| reported_model(video.as_ref()?));
            model = reported.unwrap_or("zed-x").into();
        }
        // Number connectors from 1, as labelled on the ZED Box.
        let connector = port + 1;
        let names: &[&'static str] = match feeds.len() {
            1 => &["mono"],
            2 => &["left", "right"],
            count => bail!("connector {connector}: {count} camera feeds"),
        };
        let feeds = feeds
            .into_values()
            .zip(names)
            .map(|((guid, video), &name)| Feed {
                name,
                guid,
                detected: video.is_some(),
            })
            .collect();
        let camera = Camera {
            id: format!("port{port}"),
            label: format!("{} · connector {connector}", display_name(&model)),
            sensor: sensor_name(&model),
            model,
            port,
            feeds,
            modes: Vec::new(),
        };
        if cameras.insert(port, camera).is_some() {
            bail!("connector {connector}: more than one camera family bound");
        }
    }
    Ok(cameras.into_values().collect())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Fixture {
        _root: tempfile::TempDir,
        sys: Sysfs,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let root = tempfile::tempdir()?;
            let sys = Sysfs {
                device_tree: root.path().join("dt"),
                video: root.path().join("video4linux"),
                i2c: root.path().join("i2c"),
            };
            fs::create_dir_all(sys.device_tree.join("bus@0/i2c@3180000"))?;
            Ok(Self { _root: root, sys })
        }

        fn bus(&self) -> PathBuf {
            self.sys.device_tree.join("bus@0/i2c@3180000")
        }

        fn serializer(&self, port: u32, model: &str) -> Result<u32> {
            let node = self.bus().join(format!("ser_{port}_{model}"));
            fs::create_dir_all(&node)?;
            let handle = 100 + port * 10 + u32::try_from(model.len())?;
            fs::write(node.join("phandle"), handle.to_be_bytes())?;
            fs::write(node.join("teka,port"), port.to_be_bytes())?;
            fs::write(node.join("teka,model"), format!("{model}\0"))?;
            Ok(handle)
        }

        fn sensor(&self, module: u32, name: &str, link: u32, stream: u32) -> Result<PathBuf> {
            let node = self.bus().join(name);
            fs::create_dir_all(&node)?;
            fs::write(node.join("teka,link"), link.to_be_bytes())?;
            fs::write(node.join("teka,stream"), stream.to_be_bytes())?;
            let driver = self.sys.device_tree.join(format!(
                "tegra-camera-platform/modules/module{module:x}/drivernode0"
            ));
            fs::create_dir_all(&driver)?;
            fs::write(
                driver.join("sysfs-device-tree"),
                format!("{SYSFS_DEVICE_TREE}/bus@0/i2c@3180000/{name}\0"),
            )?;
            Ok(node)
        }

        fn bind(
            &self,
            video: u32,
            sensor: &Path,
            device: &str,
            info: Option<(&str, &str)>,
        ) -> Result<()> {
            let i2c = self.sys.i2c.join(device);
            fs::create_dir_all(&i2c)?;
            symlink(sensor, i2c.join("of_node"))?;
            let node = self.sys.video.join(format!("video{video}"));
            fs::create_dir_all(&node)?;
            fs::write(node.join("name"), format!("vi-output, zedx {device}\n"))?;
            if let Some((serial, marker)) = info {
                fs::create_dir(node.join("zed_info"))?;
                fs::write(node.join("zed_info/serial"), format!("{serial}\n"))?;
                fs::write(node.join("zed_info/model_id"), format!("{marker}\n"))?;
            }
            Ok(())
        }
    }

    #[test]
    fn discovers_bound_cameras_and_refines_stereo_models() -> Result<()> {
        let fixture = Fixture::new()?;
        // Connector 0 detects a stereo camera; its mono candidate stays unbound.
        let stereo = fixture.serializer(0, "zed-x")?;
        let mono = fixture.serializer(0, "zed-x-one-gs")?;
        let left = fixture.sensor(0, "zedx_left_0@38", stereo, 0)?;
        let right = fixture.sensor(1, "zedx_right_0@20", stereo, 1)?;
        fixture.sensor(4, "zedxone_gs_0@10", mono, 0)?;
        fixture.bind(3, &left, "2-0038", Some(("90000001", "8")))?;
        fixture.bind(1, &right, "2-0020", None)?;
        // Connector 1 stays listed with one feed unbound.
        let partial = fixture.serializer(1, "zed-x")?;
        let left = fixture.sensor(2, "zedx_left_1@39", partial, 0)?;
        fixture.sensor(3, "zedx_right_1@21", partial, 1)?;
        fixture.bind(0, &left, "2-0039", Some(("50000002", "3")))?;

        let cameras = discover(&fixture.sys)?;
        let summary: Vec<_> = cameras
            .iter()
            .map(|camera| {
                let feeds: Vec<_> = camera
                    .feeds
                    .iter()
                    .map(|feed| (feed.name, feed.guid, feed.detected))
                    .collect();
                (
                    camera.id.as_str(),
                    camera.model.as_str(),
                    camera.detected(),
                    feeds,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "port0",
                    "zed-x-nano",
                    true,
                    vec![("left", 0, true), ("right", 1, true)]
                ),
                (
                    "port1",
                    "zed-x-mini",
                    false,
                    vec![("left", 2, true), ("right", 3, false)]
                ),
            ]
        );
        assert_eq!(cameras[0].label, "ZED X Nano · connector 1");
        Ok(())
    }

    #[test]
    fn offers_only_modes_argus_enumerates_on_every_feed() -> Result<()> {
        let fixture = Fixture::new()?;
        let handle = fixture.serializer(0, "zed-x")?;
        let left = fixture.sensor(0, "zedx_left_0@38", handle, 0)?;
        fixture.sensor(1, "zedx_right_0@20", handle, 1)?;
        fixture.bind(0, &left, "2-0038", None)?;
        let mut camera = discover(&fixture.sys)?.remove(0);
        let mode = |width, height, min_fps, max_fps| ArgusMode {
            width,
            height,
            min_fps,
            max_fps,
        };
        let sensors = [
            ArgusSensor {
                guid: 0,
                modes: vec![mode(1920, 1200, 15, 60), mode(960, 600, 15, 120)],
            },
            ArgusSensor {
                guid: 1,
                modes: vec![mode(1920, 1200, 15, 30), mode(960, 600, 15, 120)],
            },
        ];
        camera.set_modes(&sensors, &Mode::HARDWARE);
        assert_eq!(camera.modes, [Mode::Hd1200At30, Mode::SvgaAt120]);
        camera.set_modes(&sensors, &Mode::SOFTWARE);
        assert_eq!(camera.modes, Mode::SOFTWARE);
        camera.set_modes(&sensors[..1], &Mode::HARDWARE);
        assert!(camera.modes.is_empty());
        Ok(())
    }
}
