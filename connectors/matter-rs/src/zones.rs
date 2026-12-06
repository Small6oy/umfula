//! Motion zones: the Zone Management cluster (0x0550) on endpoint 1, and what the push-AV recorder needs
//! from it.
//!
//! - Controllers draw zones (`CreateTwoDCartesianZone`, polygons in the camera's sensor pixels, up to
//!   `TwoDCartesianMax`) and give motion zones triggers (`CreateOrUpdateTrigger`). The handler is
//!   rs-matter's (`zone_mgmt.rs`); the hooks here keep a copy of the zones and triggers that any thread
//!   can read, and save them per client next to the Matter state (`zones.json`), as tls.json.
//! - Motion comes from umfula (`MOTION <stream> boxes`): the camera's boxes of moving objects, 0-1 of the
//!   frame. A box counts for a zone when it overlaps the zone's polygon ([`hits`]). A zone with a
//!   trigger then reports activity (`ZoneTriggered` / `ZoneStopped`, the handler's timing), and push
//!   transports with that zone in their `MotionZones` start or extend a recording (recording.rs).
//!   A transport without zones (no list, an empty list or a null zone) follows motion anywhere.
//! - Motion options of push transports are checked as the connectedhomeip cluster does
//!   ([`motion_options`], [`check_zone_list`]): PerZoneSensitivity is on, so each zone has its own sensitivity and the
//!   transport none.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::{info, warn};
use rs_matter::dm::clusters::app::push_av_stream::{PushAvError, TransportTriggerOptionsStruct, TransportTriggerTypeEnum};
use rs_matter::dm::clusters::app::zone_mgmt::{
    MAX_ZONE_VERTICES, Trigger, Zone, ZoneError, ZoneMgmtConfig, ZoneMgmtHandler, ZoneMgmtHooks, ZoneSourceEnum, ZoneTypeEnum,
    ZoneUseEnum,
};
use serde::{Deserialize, Serialize};

/// Zones this camera keeps (all user-defined), as the connectedhomeip camera app.
pub const MAX_ZONES: u8 = 10;
pub const NZ: usize = MAX_ZONES as usize;
pub const NV: usize = MAX_ZONE_VERTICES;
pub const NT: usize = NZ;
pub const SENSITIVITY_MAX: u8 = 10;

pub type ZoneMgmt = ZoneMgmtHandler<&'static ZoneHooks, NZ, NV, NT>;

/// 2-D zones drawn by users, each trigger with its own sensitivity (as the connectedhomeip camera app;
/// the Push AV tests read PerZoneSensitivity here).
pub const FEATURES: u32 = rs_matter::dm::clusters::app::zone_mgmt::Feature::TWO_DIMENSIONAL_CARTESIAN_ZONE.bits()
    | rs_matter::dm::clusters::app::zone_mgmt::Feature::USER_DEFINED.bits()
    | rs_matter::dm::clusters::app::zone_mgmt::Feature::PER_ZONE_SENSITIVITY.bits();

/// The cluster as this camera has it.
pub const CLUSTER: rs_matter::dm::Cluster<'static> = ZoneMgmt::CLUSTER.with_features(FEATURES);

/// The handler's settings for a camera whose sensor is `w` x `h`.
pub fn config(w: u16, h: u16) -> ZoneMgmtConfig {
    ZoneMgmtConfig {
        max_zones: MAX_ZONES,
        max_user_defined_zones: MAX_ZONES,
        sensitivity_max: SENSITIVITY_MAX,
        default_sensitivity: SENSITIVITY_MAX.div_ceil(2),
        two_d_cartesian_max: (w.saturating_sub(1), h.saturating_sub(1)),
    }
}

/// One zone as kept (and saved).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ZoneInfo {
    pub id: u16,
    pub name: String,
    /// 0 motion, 1 privacy, 2 focus.
    #[serde(rename = "use")]
    pub zone_use: u8,
    pub vertices: Vec<(u16, u16)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct TriggerInfo {
    pub zone: u16,
    pub initial: u32,
    pub augmentation: u32,
    pub max: u32,
    pub blind: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<u8>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    zones: Vec<ZoneInfo>,
    triggers: Vec<TriggerInfo>,
    #[serde(default)]
    sensitivity: Option<u8>,
}

fn use_code(u: ZoneUseEnum) -> u8 {
    match u {
        ZoneUseEnum::Motion => 0,
        ZoneUseEnum::Privacy => 1,
        ZoneUseEnum::Focus => 2,
    }
}

fn use_of(code: u8) -> ZoneUseEnum {
    match code {
        1 => ZoneUseEnum::Privacy,
        2 => ZoneUseEnum::Focus,
        _ => ZoneUseEnum::Motion,
    }
}

impl ZoneInfo {
    fn of(z: &Zone<NV>) -> Self {
        ZoneInfo {
            id: z.zone_id,
            name: z.name.as_str().to_string(),
            zone_use: use_code(z.zone_use),
            vertices: z.vertices.iter().copied().collect(),
            color: z.color.as_ref().map(|c| c.as_str().to_string()),
        }
    }

    fn to_zone(&self) -> Option<Zone<NV>> {
        let mut name = rs_matter::utils::storage::String::new();
        name.push_str(self.name.get(..self.name.len().min(32))?).ok()?;
        let mut vertices = rs_matter::utils::storage::Vec::new();
        for v in &self.vertices {
            vertices.push(*v).ok()?;
        }
        let color = match &self.color {
            Some(c) => {
                let mut s = rs_matter::utils::storage::String::new();
                s.push_str(c).ok()?;
                Some(s)
            }
            None => None,
        };
        Some(Zone {
            zone_id: self.id,
            zone_type: ZoneTypeEnum::TwoDCARTZone,
            zone_source: ZoneSourceEnum::User,
            name,
            zone_use: use_of(self.zone_use),
            vertices,
            color,
        })
    }
}

impl TriggerInfo {
    fn of(t: &Trigger) -> Self {
        TriggerInfo {
            zone: t.zone_id,
            initial: t.initial_duration,
            augmentation: t.augmentation_duration,
            max: t.max_duration,
            blind: t.blind_duration,
            sensitivity: t.sensitivity,
        }
    }

    fn to_trigger(self) -> Trigger {
        Trigger {
            zone_id: self.zone,
            initial_duration: self.initial,
            augmentation_duration: self.augmentation,
            max_duration: self.max,
            blind_duration: self.blind,
            sensitivity: self.sensitivity,
        }
    }
}

/// The handler's hooks: a copy of the zones and triggers any thread can read, saved on each change.
pub struct ZoneHooks {
    path: PathBuf,
    zones: Mutex<Vec<ZoneInfo>>,
    triggers: Mutex<Vec<TriggerInfo>>,
    sensitivity: Mutex<Option<u8>>,
}

impl ZoneHooks {
    pub fn new(path: PathBuf) -> Self {
        Self { path, zones: Mutex::default(), triggers: Mutex::default(), sensitivity: Mutex::default() }
    }

    /// Puts the saved zones back into the handler (before it serves).
    pub fn load(&self, handler: &ZoneMgmt) {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return };
        let saved: Saved = match serde_json::from_str(&text) {
            Ok(s) => s,
            Err(e) => {
                warn!("umfula-matter: {}: {e}", self.path.display());
                return;
            }
        };
        let zones: Vec<Zone<NV>> = saved.zones.iter().filter_map(ZoneInfo::to_zone).collect();
        let triggers: Vec<Trigger> = saved.triggers.iter().map(|t| t.to_trigger()).collect();
        handler.restore(&zones, &triggers, saved.sensitivity);
        info!("umfula-matter: {} zone(s), {} trigger(s) from {}", zones.len(), triggers.len(), self.path.display());
        *self.zones.lock().unwrap() = zones.iter().map(ZoneInfo::of).collect();
        *self.triggers.lock().unwrap() = handler.triggers().iter().map(TriggerInfo::of).collect();
        *self.sensitivity.lock().unwrap() = saved.sensitivity;
    }

    fn save(&self) {
        let saved = Saved {
            zones: self.zones.lock().unwrap().clone(),
            triggers: self.triggers.lock().unwrap().clone(),
            sensitivity: *self.sensitivity.lock().unwrap(),
        };
        let tmp = self.path.with_extension("json.tmp");
        let r = serde_json::to_vec_pretty(&saved)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, &self.path));
        if let Err(e) = r {
            warn!("umfula-matter: saving {}: {e}", self.path.display());
        }
    }

    /// The zones now.
    pub fn zones(&self) -> Vec<ZoneInfo> {
        self.zones.lock().unwrap().clone()
    }

    pub fn has_zone(&self, id: u16) -> bool {
        self.zones.lock().unwrap().iter().any(|z| z.id == id)
    }

    /// Motion zones with a trigger (they report ZoneTriggered).
    pub fn triggered_zones(&self) -> Vec<u16> {
        self.triggers.lock().unwrap().iter().map(|t| t.zone).collect()
    }
}

impl ZoneMgmtHooks<NV> for ZoneHooks {
    async fn zone_created(&self, zone: &Zone<NV>) -> Result<(), ZoneError> {
        self.zones.lock().unwrap().push(ZoneInfo::of(zone));
        info!("umfula-matter: zone {} \"{}\" created", zone.zone_id, zone.name.as_str());
        self.save();
        Ok(())
    }

    async fn zone_updated(&self, zone: &Zone<NV>) -> Result<(), ZoneError> {
        let info = ZoneInfo::of(zone);
        let mut zones = self.zones.lock().unwrap();
        match zones.iter_mut().find(|z| z.id == info.id) {
            Some(z) => *z = info,
            None => zones.push(info),
        }
        drop(zones);
        info!("umfula-matter: zone {} updated", zone.zone_id);
        self.save();
        Ok(())
    }

    async fn zone_removed(&self, zone_id: u16) -> Result<(), ZoneError> {
        self.zones.lock().unwrap().retain(|z| z.id != zone_id);
        info!("umfula-matter: zone {zone_id} removed");
        self.save();
        Ok(())
    }

    async fn trigger_set(&self, trigger: &Trigger) -> Result<(), ZoneError> {
        let info = TriggerInfo::of(trigger);
        let mut ts = self.triggers.lock().unwrap();
        match ts.iter_mut().find(|t| t.zone == info.zone) {
            Some(t) => *t = info,
            None => ts.push(info),
        }
        drop(ts);
        self.save();
        Ok(())
    }

    async fn trigger_removed(&self, zone_id: u16) -> Result<(), ZoneError> {
        self.triggers.lock().unwrap().retain(|t| t.zone != zone_id);
        self.save();
        Ok(())
    }

    async fn set_sensitivity(&self, value: u8) -> Result<(), ZoneError> {
        *self.sensitivity.lock().unwrap() = Some(value);
        self.save();
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Push transports' motion options
// ---------------------------------------------------------------------------------------------

/// The motion zones of a transport: None = anywhere (no list, an empty list, or a null zone in it).
pub type MotionZones = Option<Vec<u16>>;

/// A transport's motion zones as asked: (zone, null = anywhere; its sensitivity).
pub type ZoneList = Vec<(Option<u16>, Option<u8>)>;

/// Checks a transport's trigger options as the connectedhomeip cluster does first (PerZoneSensitivity
/// on: each zone has a sensitivity, the transport none), and returns its zone list. The list's own
/// rules come later, after the TLS endpoint and streams ([`check_zone_list`]).
pub fn motion_options(t: &TransportTriggerOptionsStruct<'_>) -> Result<ZoneList, PushAvError> {
    let bad = |_| PushAvError::InvalidCommand;
    let kind = t.trigger_type().map_err(bad)?;
    let zones = t.motion_zones().map_err(bad)?;
    let time = t.motion_time_control().map_err(bad)?;
    let sensitivity = t.motion_sensitivity().map_err(bad)?;
    let mut list = ZoneList::new();
    match kind {
        TransportTriggerTypeEnum::Motion => {
            let zones = zones.ok_or(PushAvError::InvalidCommand)?;
            if let Some(zones) = zones.into_option() {
                for z in zones.iter() {
                    let z = z.map_err(bad)?;
                    let sens = z.sensitivity().map_err(bad)?;
                    match sens {
                        None => return Err(PushAvError::InvalidCommand),
                        Some(s) if !(1..=10).contains(&s) => return Err(PushAvError::DynamicConstraint),
                        _ => {}
                    }
                    list.push((z.zone().map_err(bad)?.into_option(), sens));
                }
            }
            let time = time.ok_or(PushAvError::InvalidCommand)?;
            if time.initial_duration().map_err(bad)? < 1 || time.max_duration().map_err(bad)? < 1 {
                return Err(PushAvError::DynamicConstraint);
            }
        }
        TransportTriggerTypeEnum::AmbientContext => {
            if time.is_some() {
                return Err(PushAvError::InvalidCommand);
            }
        }
        _ => {
            if zones.is_some() || time.is_some() {
                return Err(PushAvError::InvalidCommand);
            }
        }
    }
    if sensitivity.is_some() {
        return Err(PushAvError::InvalidCommand);
    }
    Ok(list)
}

/// The zone table, for the recorder (set once at start).
pub static TABLE: std::sync::OnceLock<&'static ZoneHooks> = std::sync::OnceLock::new();

/// Whether zone `id` exists.
pub fn zone_known(id: u16) -> bool {
    TABLE.get().is_some_and(|t| t.has_zone(id))
}

/// The zone list's own rules, in the cluster's order: no zone twice (nor two nulls), at most MaxZones,
/// and each named zone exists.
pub fn check_zone_list(list: &[(Option<u16>, Option<u8>)], known: impl Fn(u16) -> bool) -> Result<MotionZones, PushAvError> {
    for (i, (z, _)) in list.iter().enumerate() {
        if list[..i].iter().any(|(o, _)| o == z) {
            return Err(PushAvError::AlreadyExists);
        }
    }
    if list.len() > MAX_ZONES as usize {
        return Err(PushAvError::DynamicConstraintError);
    }
    for (z, _) in list {
        if let Some(id) = z
            && !known(*id)
        {
            return Err(PushAvError::Status(INVALID_ZONE));
        }
    }
    if list.is_empty() || list.iter().any(|(z, _)| z.is_none()) {
        return Ok(None);
    }
    Ok(Some(list.iter().filter_map(|(z, _)| *z).collect()))
}

/// Push AV Stream Transport status InvalidZone.
pub const INVALID_ZONE: u8 = 5;

/// The Push AV Stream Transport handler with `UpdateMotionZoneOptions` (command 8, not in the generated
/// adaptor): that command goes to the handler's own method, with this camera's zones; all else to the
/// generated adaptor.
pub struct PushAvAdaptor(pub &'static crate::PushAv);

impl rs_matter::dm::AsyncHandler for PushAvAdaptor {
    async fn read(&self, ctx: impl rs_matter::dm::ReadContext, reply: impl rs_matter::dm::ReadReply) -> Result<(), rs_matter::error::Error> {
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).read(ctx, reply).await
    }

    async fn write(&self, ctx: impl rs_matter::dm::WriteContext) -> Result<(), rs_matter::error::Error> {
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).write(ctx).await
    }

    async fn invoke(&self, ctx: impl rs_matter::dm::InvokeContext, reply: impl rs_matter::dm::InvokeReply) -> Result<(), rs_matter::error::Error> {
        if ctx.cmd().cmd_id == rs_matter::dm::clusters::app::push_av_stream::UPDATE_MOTION_ZONE_OPTIONS {
            return self.0.update_motion_zone_options(&ctx, true, MAX_ZONES as usize, zone_known).await;
        }
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).invoke(ctx, reply).await
    }

    fn bump_dataver(&self, ctx: impl rs_matter::dm::MatchContext) {
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).bump_dataver(ctx)
    }

    fn lifecycle(&self, ctx: impl rs_matter::dm::HandlerContext, op: rs_matter::dm::LifecycleOp) -> Result<(), rs_matter::error::Error> {
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).lifecycle(ctx, op)
    }

    async fn run(&self, ctx: impl rs_matter::dm::HandlerContext) -> Result<(), rs_matter::error::Error> {
        rs_matter::dm::clusters::decl::push_av_stream_transport::HandlerAsyncAdaptor(self.0).run(ctx).await
    }
}

// ---------------------------------------------------------------------------------------------
// Where motion is
// ---------------------------------------------------------------------------------------------

/// A box (x0, y0, x1, y1, 0-1 of the frame) in the zones' coordinates (0..=max).
fn to_zone_space(b: [f32; 4], max: (u16, u16)) -> [f32; 4] {
    let (mx, my) = (max.0 as f32, max.1 as f32);
    [b[0] * mx, b[1] * my, b[2] * mx, b[3] * my]
}

fn inside(p: (f32, f32), poly: &[(f32, f32)]) -> bool {
    let mut odd = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[j]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            odd = !odd;
        }
        j = i;
    }
    odd
}

fn cross(o: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

fn segments_cross(p1: (f32, f32), p2: (f32, f32), q1: (f32, f32), q2: (f32, f32)) -> bool {
    let (d1, d2) = (cross(q1, q2, p1), cross(q1, q2, p2));
    let (d3, d4) = (cross(p1, p2, q1), cross(p1, p2, q2));
    ((d1 > 0.0) != (d2 > 0.0)) && ((d3 > 0.0) != (d4 > 0.0))
}

/// Whether a box (zone coordinates) overlaps a polygon.
fn overlaps(b: [f32; 4], poly: &[(u16, u16)]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let poly: Vec<(f32, f32)> = poly.iter().map(|&(x, y)| (x as f32, y as f32)).collect();
    let (x0, y0, x1, y1) = (b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3]));
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
    if poly.iter().any(|p| p.0 >= x0 && p.0 <= x1 && p.1 >= y0 && p.1 <= y1) {
        return true;
    }
    if corners.iter().any(|c| inside(*c, &poly)) {
        return true;
    }
    (0..4).any(|i| {
        let (c1, c2) = (corners[i], corners[(i + 1) % 4]);
        (0..poly.len()).any(|j| segments_cross(c1, c2, poly[j], poly[(j + 1) % poly.len()]))
    })
}

/// The motion zones that the boxes (0-1 of the frame) overlap.
pub fn hits(boxes: &[[f32; 4]], zones: &[ZoneInfo], max: (u16, u16)) -> Vec<u16> {
    zones
        .iter()
        .filter(|z| z.zone_use == 0)
        .filter(|z| boxes.iter().any(|b| overlaps(to_zone_space(*b, max), &z.vertices)))
        .map(|z| z.id)
        .collect()
}

/// How long a zone counts as having motion after its last box (as umfula holds "on").
const HOLD: Duration = Duration::from_secs(10);

/// When each zone last had motion.
#[derive(Default)]
pub struct ZoneActivity {
    last: HashMap<u16, Instant>,
}

impl ZoneActivity {
    pub fn hit(&mut self, zones: &[u16], now: Instant) {
        for z in zones {
            self.last.insert(*z, now);
        }
        self.last.retain(|_, t| now.duration_since(*t) < HOLD);
    }

    /// Zones with motion now.
    pub fn active(&self, now: Instant) -> Vec<u16> {
        self.last.iter().filter(|(_, t)| now.duration_since(**t) < HOLD).map(|(z, _)| *z).collect()
    }

    pub fn clear(&mut self) {
        self.last.clear();
    }
}

// ---------------------------------------------------------------------------------------------
// Test hook: the SDK tests' app pipe
// ---------------------------------------------------------------------------------------------

/// Reads the SDK certification tests' app pipe (`--app-pipe <fifo>`, JSON lines) and passes on
/// `{"Name": "ZoneTriggered", "ZoneId": n}` as motion in zone n. Only when the option is given
/// (umfula never gives it).
#[cfg(unix)]
pub fn read_app_pipe(path: PathBuf, on_zone: impl Fn(u16) + Send + 'static) {
    std::thread::spawn(move || {
        loop {
            use std::os::unix::fs::FileTypeExt;
            // Only a FIFO: the test makes it after the device starts.
            let fifo = std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_fifo());
            let Some(text) = fifo.then(|| std::fs::read_to_string(&path).ok()).flatten() else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            for line in text.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                if v["Name"] == "ZoneTriggered"
                    && let Some(id) = v["ZoneId"].as_u64()
                {
                    info!("umfula-matter: app pipe: motion in zone {id}");
                    on_zone(id as u16);
                }
            }
        }
    });
}

/// No FIFOs on Windows: the SDK tests run on Linux.
#[cfg(not(unix))]
pub fn read_app_pipe(_path: PathBuf, _on_zone: impl Fn(u16) + Send + 'static) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(id: u16, x0: u16, y0: u16, x1: u16, y1: u16) -> ZoneInfo {
        ZoneInfo { id, name: format!("z{id}"), zone_use: 0, vertices: vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)], color: None }
    }

    #[test]
    fn boxes_hit_the_zones_they_overlap() {
        let max = (1919, 1079);
        let zones = vec![square(1, 0, 0, 959, 1079), square(2, 960, 0, 1919, 1079), square(3, 900, 500, 1000, 600)];
        // A box on the left half.
        assert_eq!(hits(&[[0.1, 0.1, 0.3, 0.4]], &zones, max), vec![1]);
        // One across the middle: both halves and the small square inside it.
        let mut h = hits(&[[0.4, 0.4, 0.6, 0.6]], &zones, max);
        h.sort();
        assert_eq!(h, vec![1, 2, 3]);
        // A small zone wholly inside a box, and a box wholly inside a zone.
        assert_eq!(hits(&[[0.45, 0.45, 0.53, 0.56]], &[zones[2].clone()], max), vec![3]);
        assert!(hits(&[[0.0, 0.0, 0.05, 0.05]], &[zones[2].clone()], max).is_empty());
        // Privacy zones never count.
        let mut p = square(4, 0, 0, 1919, 1079);
        p.zone_use = 1;
        assert!(hits(&[[0.1, 0.1, 0.2, 0.2]], &[p], max).is_empty());
    }

    #[test]
    fn a_triangle_is_not_its_bounding_box() {
        let tri = ZoneInfo { id: 1, name: "t".into(), zone_use: 0, vertices: vec![(0, 0), (1000, 0), (0, 1000)], color: None };
        // Near the corner the triangle leaves out.
        assert!(hits(&[[0.9, 0.9, 0.95, 0.95]], std::slice::from_ref(&tri), (1000, 1000)).is_empty());
        assert_eq!(hits(&[[0.1, 0.1, 0.2, 0.2]], &[tri], (1000, 1000)), vec![1]);
    }

    #[test]
    fn zone_lists_follow_the_cluster_rules() {
        let known = |id: u16| id <= 3;
        assert_eq!(check_zone_list(&[], known), Ok(None));
        assert_eq!(check_zone_list(&[(None, Some(4))], known), Ok(None));
        assert_eq!(check_zone_list(&[(Some(1), Some(4)), (Some(2), Some(4))], known), Ok(Some(vec![1, 2])));
        assert_eq!(check_zone_list(&[(Some(1), None), (Some(1), None)], known), Err(PushAvError::AlreadyExists));
        assert_eq!(check_zone_list(&[(None, None), (Some(1), None), (None, None)], known), Err(PushAvError::AlreadyExists));
        assert_eq!(check_zone_list(&[(Some(14), None)], known), Err(PushAvError::Status(INVALID_ZONE)));
        let many: Vec<(Option<u16>, Option<u8>)> = (0..=MAX_ZONES as u16).map(|i| (Some(i), Some(4))).collect();
        assert_eq!(check_zone_list(&many, known), Err(PushAvError::DynamicConstraintError));
    }

    #[test]
    fn activity_holds_for_a_while() {
        let mut a = ZoneActivity::default();
        let t = Instant::now();
        a.hit(&[2], t);
        assert_eq!(a.active(t + Duration::from_secs(5)), vec![2]);
        assert!(a.active(t + Duration::from_secs(11)).is_empty());
    }

    #[test]
    fn zones_survive_saving() {
        let z = square(7, 10, 10, 20, 20);
        let back = ZoneInfo::of(&z.to_zone().unwrap());
        assert_eq!(back, z);
        let t = TriggerInfo { zone: 7, initial: 10, augmentation: 5, max: 20, blind: 1, sensitivity: Some(4) };
        assert_eq!(TriggerInfo::of(&t.to_trigger()), t);
    }
}
