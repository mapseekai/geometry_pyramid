//! Tile materialization for a registered pyramid.
//!
//! We delegate the heavy geometry work to PostGIS via SPI — `ST_TileEnvelope`,
//! `ST_AsMVTGeom`, and the `ST_AsMVT` aggregate are well-tested and avoid
//! re-implementing the MVT codec inside the extension. Our job is to drive
//! them in the right order.

use crate::config::PyramidConfig;
use crate::prepared::PreparedBuildSource;
use crate::source::PyramidSource;
use crate::storage::{self, DbError, Relation};
use crate::tile_rect::TileRect;
use pgrx::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::Write as _;
use std::time::Instant;

#[derive(Clone, Copy, serde::Deserialize)]
pub(crate) struct Bbox {
    xmin: f64,
    ymin: f64,
    xmax: f64,
    ymax: f64,
}

#[derive(Clone, Copy)]
pub(crate) enum BuildPath<'a> {
    Source,
    Prepared(&'a PreparedBuildSource),
    Points(&'a PreparedBuildSource),
    FeatureDriven(&'a PreparedBuildSource),
}

/// Per-zoom build outcome, consumed by the stats layer.
#[derive(Clone, Copy, Debug)]
pub struct ZoomBuildResult {
    pub z: u8,
    pub tiles: i64,
    pub total_bytes: i64,
    pub max_tile_bytes: i64,
    pub build_ms: i64,
    pub attempts: u32,
    pub(crate) knobs: ZoomKnobs,
}

/// (tile_count, total_bytes, max_tile_bytes) for one zoom of a tile table.
pub(crate) fn zoom_stats(
    storage_table: &str,
    z: u8,
) -> Result<(i64, i64, i64), Box<dyn Error + Send + Sync>> {
    let row: Option<String> = Spi::get_one_with_args(
        &format!(
            r#"SELECT json_build_array(
                   count(*),
                   COALESCE(sum(octet_length(mvt)), 0),
                   COALESCE(max(octet_length(mvt)), 0))::text
               FROM ONLY {storage_table} WHERE z = $1"#
        ),
        &[(z as i32).into()],
    )?;
    let s = row.ok_or("zoom_stats returned no row")?;
    let arr: [i64; 3] = serde_json::from_str(&s)?;
    Ok((arr[0], arr[1], arr[2]))
}

/// Independent backends cannot read a caller's own writes, fixed snapshot, or
/// session identity. Capture this before registering a new output relation.
pub(crate) fn autonomous_context() -> bool {
    // SAFETY: called in the active backend transaction before SPI assigns an XID.
    unsafe {
        !pg_sys::IsTransactionBlock()
            && pg_sys::GetTopTransactionIdIfAny() == pg_sys::InvalidTransactionId
            && pg_sys::XactIsoLevel == pg_sys::XACT_READ_COMMITTED as i32
            && pg_sys::GetUserId() == pg_sys::GetSessionUserId()
            && pg_sys::GetUserId() == pg_sys::GetAuthenticatedUserId()
    }
}

/// Opaque views, inheritance trees, custom types and RLS can depend on
/// caller-local state. Keep those sources on the coordinator.
fn plain_worker_source(
    rel: &Relation,
    output: &Relation,
    src: PyramidSource,
) -> Result<bool, spi::Error> {
    let attrs: Vec<String> = src
        .cfg
        .attributes
        .iter()
        .chain(
            src.cfg
                .build_rules
                .iter()
                .filter_map(|r| r.attr_fields.as_ref())
                .flatten(),
        )
        .chain(
            src.cfg
                .build_rules
                .iter()
                .filter_map(|r| r.point_grid.as_ref()?.keep_field.as_ref()),
        )
        .cloned()
        .collect();
    Spi::get_one_with_args::<bool>(
        "SELECT c.relkind='r' AND c.relpersistence='p' AND NOT c.relrowsecurity
         AND NOT c.relhassubclass AND pg_catalog.has_table_privilege(c.oid,'UPDATE,DELETE,TRUNCATE')
         AND pg_catalog.has_table_privilege(c.oid,'SELECT')
         AND NOT EXISTS (SELECT FROM pg_catalog.pg_event_trigger WHERE evtenabled<>'D' AND evtevent IN ('ddl_command_start','ddl_command_end'))
         AND NOT EXISTS (SELECT FROM pg_catalog.pg_trigger
             WHERE tgrelid IN ($2,'public.geometry_pyramid_stats'::regclass) AND tgenabled<>'D')
         AND NOT EXISTS (SELECT FROM pg_catalog.pg_rewrite
             WHERE ev_class IN ($2,'public.geometry_pyramid_stats'::regclass) AND ev_enabled<>'D')
         AND NOT EXISTS (SELECT FROM pg_catalog.pg_attribute a
             WHERE a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped AND (
               a.attgenerated='v' OR
               (a.attname=$3 AND a.atttypid NOT IN ('int2'::regtype,'int4'::regtype,'int8'::regtype)) OR
               (a.attname=$4 AND NOT EXISTS (
                  SELECT FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
                  JOIN pg_catalog.pg_type t ON t.oid=d.objid
                  WHERE d.classid='pg_type'::regclass AND d.objid=a.atttypid AND d.deptype='e'
                    AND d.refclassid='pg_extension'::regclass AND e.extname='postgis' AND t.typname='geometry')) OR
               (a.attname=ANY($5) AND a.atttypid NOT IN ('int2'::regtype,'int4'::regtype,'int8'::regtype,
                 'bool'::regtype,'text'::regtype,'varchar'::regtype,'bpchar'::regtype,'float4'::regtype,'float8'::regtype))))
         FROM pg_catalog.pg_class c WHERE c.oid=$1",
        &[pg_sys::Oid::from(rel.oid).into(),pg_sys::Oid::from(output.oid).into(),
          src.fid_column.into(),src.geom_column.into(),attrs.into()],
    ).map(|v| v==Some(true))
}

/// Empty-cell probes, simple point pairs, and geometry vertices have different
/// costs. See the scheduling measurements in docs/user-data-build-performance.md.
fn enough_candidate_work(src: PyramidSource, rect: &TileRect) -> Result<bool, spi::Error> {
    const MIN_PAIRS: u32 = 524288;
    const MIN_EXTRA_VERTICES: u32 = 8192;
    const SAMPLE_ROWS: u32 = 256;
    let cells = rect.cell_count();
    if cells <= PARALLEL_MIN_CELLS {
        return Ok(false);
    }
    if src.cfg.split_size == 0
        && !config_allows_feature_driven(src.cfg)
        && cells >= MIN_GRID_CELLS
        && (src.cfg.prepared_build || !indexed_sparse_grid(src, rect)?)
    {
        return Ok(true);
    }
    let table = src.source_table;
    let geom = src.geom_column;
    let sql = format!(
        r#"WITH sample AS MATERIALIZED (
             SELECT ST_Transform("{geom}",3857) AS geom_tile FROM {table}
             WHERE "{geom}" IS NOT NULL AND NOT ST_IsEmpty("{geom}") LIMIT {SAMPLE_ROWS}
         ), costs AS (
             SELECT count(*) AS sampled, avg({CANDIDATE_PAIRS}) AS pairs,
                    avg(ST_NPoints(geom_tile)-1) AS extra_vertices FROM sample {TILE_GRID}
         )
         SELECT COALESCE(GREATEST(pairs/{MIN_PAIRS}::float8,extra_vertices/{MIN_EXTRA_VERTICES}::float8) *
             CASE WHEN sampled < {SAMPLE_ROWS} THEN sampled
                  WHEN c.reltuples > 0 THEN GREATEST(sampled,c.reltuples)
                  ELSE (SELECT count(*) FROM (SELECT 1 FROM {table}
                        WHERE "{geom}" IS NOT NULL LIMIT {MIN_PAIRS}) counted) END >= 1,false)
         FROM costs,pg_catalog.pg_class c WHERE c.oid=pg_catalog.to_regclass($7)"#
    );
    let mut args = Vec::from(candidate_args(rect, src.cfg));
    args.push(table.into());
    Spi::get_one_with_args(&sql, &args).map(|v| v == Some(true))
}

pub fn build(
    src: PyramidSource,
    source: &Relation,
    output: &Relation,
    autonomous: bool,
) -> Result<i64, DbError> {
    let cfg = src.cfg;
    if cfg.effective_parallel() > 1 && cfg.tile_size_budget_bytes > 0 {
        return Err("tileSizeBudgetBytes (budget retry) is not supported with parallel > 1".into());
    }
    let mut execution_cfg = Cow::Borrowed(cfg);
    let mut bounds = None;
    if cfg.effective_parallel() > 1 {
        // Take the source lock before computing the authoritative parallel extent.
        let local_rules = cfg.build_rules.iter().any(|r| {
            r.filter.is_some()
                || r.sample
                    .as_ref()
                    .is_some_and(|sample| sample.key.iter().any(|k| k != "fid"))
        });
        let uses_work_name = source.schema == output.schema
            && [
                format!("_gp_shadow_{}", src.name),
                format!("_gp_prep_{}", src.name),
            ]
            .contains(&source.name);
        // SHARE freezes committed input across worker transactions without waiting for a writer.
        let locked = autonomous
            && !local_rules
            && !uses_work_name
            && plain_worker_source(source, output, src)?
            // SAFETY: this transaction already holds an access-share lock on the resolved source OID.
            && unsafe {
                pg_sys::ConditionalLockRelationOid(source.oid.into(), pg_sys::ShareLock as i32)
            };
        if locked {
            // Stats cleanup can fire caller-local writes just like output DELETE.
            // Hold its write lock across the final hook check and cleanup.
            Spi::run("LOCK TABLE ONLY public.geometry_pyramid_stats IN ROW EXCLUSIVE MODE")?;
        }
        let eligible = locked && plain_worker_source(source, output, src)?;
        if eligible {
            bounds = source_bbox(src.source_table, src.geom_column, cfg.tile_srs)?;
        }
        let worthwhile = match bounds {
            Some(bbox) => enough_candidate_work(src, &build_rect(cfg, cfg.max_zoom, bbox))?,
            None => false,
        };
        // Stale scratch DDL belongs to this transaction. A worker could neither
        // see its uncommitted removal nor replay the caller's DROP hooks.
        let recovered = worthwhile
            && crate::shadow::reclaim_for_retry(
                &output.schema,
                src.name,
                uses_prepared_build(cfg),
            )?;
        if !worthwhile || recovered {
            if locked {
                // SAFETY: this backend acquired the matching SHARE lock above.
                unsafe { pg_sys::UnlockRelationOid(source.oid.into(), pg_sys::ShareLock as i32) };
            }
            bounds = None;
            execution_cfg.to_mut().parallel = 1;
            notice!("geometry_pyramid: using caller-local build");
        }
    }
    let src = PyramidSource {
        cfg: &execution_cfg,
        ..src
    };
    let main = output.sql();
    // DELETE and replacement rows share one transaction. Readers retain the
    // previous committed version, table OID, grants and dependencies.
    Spi::run(&format!("DELETE FROM ONLY {main}"))?;
    if src.cfg.effective_parallel() == 1 {
        return build_into(
            src,
            &main,
            &output.schema,
            bounds.filter(|_| !uses_prepared_build(src.cfg)),
        );
    }
    let shadow = spi::quote_qualified_identifier(
        output.schema.as_str(),
        &format!("_gp_shadow_{}", src.name),
    );
    crate::worker::create_stage(
        &shadow,
        storage::tile_table_create_sql(&shadow, true),
        60_000,
    )?;
    let count = build_into(
        src,
        &shadow,
        &output.schema,
        bounds.filter(|_| !uses_prepared_build(src.cfg)),
    )?;
    Spi::run(&format!(
        "INSERT INTO {main} (z,x,y,format,srid,mvt) SELECT z,x,y,format,srid,mvt FROM ONLY {shadow}"
    ))?;
    crate::shadow::check(&shadow)?.drop_table()?;
    Ok(count)
}

pub(crate) fn rebuild_local(src: PyramidSource, output: &Relation) -> Result<i64, DbError> {
    let mut cfg = src.cfg.clone();
    cfg.parallel = 1;
    let main = output.sql();
    Spi::run(&format!("DELETE FROM ONLY {main}"))?;
    build_into(
        PyramidSource { cfg: &cfg, ..src },
        &main,
        &output.schema,
        None,
    )
}

pub(crate) fn build_rect(cfg: &PyramidConfig, z: u8, bbox: Bbox) -> TileRect {
    // PostGIS && compares outward-rounded float4 boxes. Starting from a
    // nearest float, step out once for the feature and once for the tile.
    // Also cover cancellation in the inverse grid calculation near zero.
    let pad = f64::from(cfg.tile_extend) * cfg.pixel_size_m(z)
        + 4.0 * f64::EPSILON * crate::config::WEBMERC_FULL_SPAN_M;
    let lower = |m: f64| f64::from((m as f32).next_down().next_down()) - pad;
    let upper = |m: f64| f64::from((m as f32).next_up().next_up()) + pad;
    TileRect::intersecting_bbox_m(
        z,
        lower(bbox.xmin),
        lower(bbox.ymin),
        upper(bbox.xmax),
        upper(bbox.ymax),
    )
}

/// The build loop, writing into an arbitrary target table.
fn build_into(
    src: PyramidSource,
    storage_table: &str,
    storage_schema: &str,
    source_bounds: Option<Bbox>,
) -> Result<i64, Box<dyn Error + Send + Sync>> {
    // A full build replaces the complete zoom set, including an empty source.
    // This shares the publication transaction, so failures restore old stats.
    crate::stats::delete_stats(src.name)?;
    // Check trusted SQL predicates before projecting or slicing any rows.
    for (k, rule) in src.cfg.build_rules.iter().enumerate() {
        if let Some(filter) = &rule.filter {
            let probe = format!(
                r#"SELECT 1 FROM {} WHERE ({}) AND false LIMIT 1"#,
                src.source_table, filter
            );
            Spi::run(&probe).map_err(|e| format!("buildRules[{k}] filter is invalid: {e}"))?;
        }
        if let Some(field) = rule.point_grid.as_ref().and_then(|g| g.keep_field.as_ref()) {
            let probe = format!(
                r#"SELECT COALESCE(src."{field}",false) FROM {} src WHERE false"#,
                src.source_table
            );
            Spi::run(&probe).map_err(|e| {
                format!("buildRules[{k}].pointGrid.keepField must name a boolean column: {e}")
            })?;
        }
    }

    let parallel = src.cfg.effective_parallel() > 1;
    let mut prepared = if uses_prepared_build(src.cfg) {
        let options = if config_allows_feature_major_points(src.cfg) {
            crate::prepared::PreparedBuildOptions::without_geom_tile_index()
        } else {
            crate::prepared::PreparedBuildOptions::with_geom_tile_index()
        };
        Some(if parallel {
            // Committed + worker-visible. The transform/index runs once here as
            // a serial prefix (it borrows the build's own timeout), then every
            // worker reads the result instead of re-transforming the source.
            crate::prepared::prepare_source_committed(
                src,
                storage_schema,
                options,
                src.cfg.build_timeout_ms,
            )?
        } else {
            crate::prepared::prepare_source_for_build(src, options)?
        })
    } else {
        None
    };
    // Prepared geometry is already in tile SRS. Computing its extent here
    // avoids transforming the complete source a second time just for the bbox.
    let bbox = match prepared.as_ref() {
        Some(p) => bbox_from_query(
            &format!(r#"SELECT ST_Extent(geom_tile) AS g FROM {}"#, p.table),
            &[],
        )?,
        None => match source_bounds {
            Some(bounds) => Some(bounds),
            None => source_bbox(src.source_table, src.geom_column, src.cfg.tile_srs)?,
        },
    };
    let Some(bbox) = bbox else {
        if let Some(p) = &prepared {
            crate::prepared::drop_prepared(&p.table, parallel)?;
        }
        notice!(
            "geometry_pyramid: source table '{}' has no rows; pyramid '{}' is empty",
            src.source_table,
            src.name
        );
        return Ok(0); // The caller still publishes the empty shadow.
    };
    let feature_major_points = if let Some(prepared) = prepared.as_mut() {
        should_use_feature_major_points(src, prepared)?
    } else {
        false
    };

    // Feature-driven enumeration (the all-geometry generalization of
    // feature-major): decided once here. The prep check tells us whether it can
    // pay off at all; `rows` is hoisted out of the zoom loop because the per-zoom
    // gate consults it on every iteration. Feature-major (points) wins outright
    // when it applies, so the two are mutually exclusive.
    let (feature_driven_allowed, feature_driven_rows) = match prepared.as_ref() {
        Some(prepared) if !feature_major_points => should_use_feature_driven(src, prepared, bbox)?,
        _ => (false, 0),
    };

    let mut total: i64 = 0;
    for z in src.cfg.min_zoom..=src.cfg.max_zoom {
        let rect = build_rect(src.cfg, z, bbox);
        let point_grid = src.cfg.point_grid_at(z).is_some();
        // Grid thinning works on clipped rows from the tile-major pipeline.
        if point_grid && rect.cell_count() > 1 {
            if let Some(prepared) = prepared.as_mut() {
                crate::prepared::ensure_geom_tile_index(prepared)?;
            }
        }
        let feature_driven = if point_grid {
            false
        } else if feature_driven_allowed
            && feature_driven_zoom_beneficial(&rect, feature_driven_rows)
        {
            true
        } else if let Some(prepared) = prepared.as_ref().filter(|_| !feature_major_points) {
            let reuse = repeated_simplification_worthwhile(src.cfg, &rect, prepared)?;
            if reuse {
                notice!(
                    "geometry_pyramid: pyramid '{}' z={} reuses simplification across tiles",
                    src.name,
                    z
                );
            }
            reuse
        } else {
            false
        };
        let path = match prepared.as_ref() {
            Some(p) if !point_grid && feature_major_points && rect.cell_count() > 1 => {
                BuildPath::Points(p)
            }
            Some(p) if feature_driven => BuildPath::FeatureDriven(p),
            Some(p) => BuildPath::Prepared(p),
            None => BuildPath::Source,
        };
        let result = build_zoom_level_with_budget(src, storage_table, &rect, path)?;
        crate::stats::upsert_zoom_stats(src.name, &result)?;
        total += result.tiles;
    }

    if let Some(p) = &prepared {
        crate::prepared::drop_prepared(&p.table, parallel)?;
    }
    Ok(total)
}

/// Whether to materialize a prepared (pre-transformed) source table. Now
/// parallel-agnostic: under `parallel>1` the table is committed and
/// worker-visible (see [`crate::prepared::prepare_source_committed`]) so the
/// workers can run the fast prepared/feature-driven path on their strips
/// instead of re-transforming the source per strip per zoom (the baseline).
fn uses_prepared_build(cfg: &PyramidConfig) -> bool {
    cfg.prepared_build
}

/// Feature-major *points* stays single-backend: its pipeline bins every point
/// arithmetically with no GiST prefilter, so a worker handed one x-strip would
/// still scan and bin the whole point set — `W` workers ⇒ `W×` the work, a net
/// loss. Under `parallel>1` a point source falls to the prepared tile-major or
/// (when enabled) feature-driven path, both of which are strip-bounded.
fn config_allows_feature_major_points(cfg: &PyramidConfig) -> bool {
    cfg.prepared_build
        && cfg.effective_parallel() == 1
        && cfg.feature_major_points
        && cfg.tile_srs == 3857
}

/// `featureMajorPoints` only pays off when the pyramid is deep enough that the
/// top zoom levels dominate the build. Feature-major cost is ~flat per zoom
/// (O(features)), while tile-major cost grows ~4x per zoom (O(R(z)) bbox-cell
/// enumerate + GiST-probe), so for shallow pyramids the many cheap low zooms —
/// where feature-major's fixed per-feature binning is the slower path — dominate
/// the build. The `featureMajorMinZoom` knob (default 13) gates this; below it we
/// fall back to prepared tile-major so shallow pyramids don't regress.
fn feature_major_zoom_sufficient(cfg: &PyramidConfig) -> bool {
    cfg.max_zoom >= cfg.feature_major_min_zoom
}

fn should_use_feature_major_points(
    src: PyramidSource,
    prepared: &mut crate::prepared::PreparedBuildSource,
) -> Result<bool, spi::Error> {
    if !config_allows_feature_major_points(src.cfg) {
        if src.cfg.feature_major_points && src.cfg.tile_srs != 3857 {
            notice!(
                "geometry_pyramid: featureMajorPoints=true requires tileSRS=3857; using prepared tile-major path"
            );
        } else if src.cfg.feature_major_points && src.cfg.effective_parallel() > 1 {
            // Explain the silent demotion: feature-major points is single-backend
            // (see `config_allows_feature_major_points`), so under parallel>1 the
            // build runs the worker-parallel prepared tile-major / feature-driven
            // path instead. Without this the user gets no signal their knob was
            // dropped. Print the resolved count so `parallel:0` (auto) reads true.
            notice!(
                "geometry_pyramid: featureMajorPoints=true is single-backend; under parallel={} using the worker-parallel prepared tile-major path instead",
                src.cfg.effective_parallel()
            );
        }
        return Ok(false);
    }

    if !feature_major_zoom_sufficient(src.cfg) {
        notice!(
            "geometry_pyramid: featureMajorPoints=true skipped — maxZoom {} is below featureMajorMinZoom {} where it pays off; using prepared tile-major path",
            src.cfg.max_zoom,
            src.cfg.feature_major_min_zoom
        );
        crate::prepared::ensure_geom_tile_index(prepared)?;
        return Ok(false);
    }

    if !prepared_table_is_point_only(prepared)? {
        notice!(
            "geometry_pyramid: featureMajorPoints=true requires a pure POINT source; using prepared tile-major path"
        );
        crate::prepared::ensure_geom_tile_index(prepared)?;
        return Ok(false);
    }

    notice!(
        "geometry_pyramid: featureMajorPoints=true enabled for pyramid '{}'",
        src.name
    );
    Ok(true)
}

fn prepared_table_is_point_only(
    prepared: &crate::prepared::PreparedBuildSource,
) -> Result<bool, spi::Error> {
    Spi::get_one::<bool>(&format!(
        r#"SELECT COALESCE(bool_and(geom_type = 'POINT'), false)
           FROM {table}
           WHERE geom_tile IS NOT NULL"#,
        table = prepared.table
    ))
    .map(|opt| opt.unwrap_or(false))
}

/// Per-zoom gate for feature-driven enumeration: engage only when the full tile
/// lattice `R(z)` exceeds this multiple of the source row count — i.e. the bbox
/// is sparse enough at this zoom that empty-cell enumeration dominates. Below it,
/// the dense tile-major path is as fast and avoids the per-feature explode. The
/// guard, not this constant, is what makes the knob safe, so it is not tuned hard.
const FEATURE_DRIVEN_MIN_FILL_RATIO: f64 = 2.0;

fn config_allows_feature_driven(cfg: &PyramidConfig) -> bool {
    uses_prepared_build(cfg) && cfg.feature_driven_enum && cfg.tile_srs == 3857
}

// Same buffer, safety pad and clipping bounds for scheduling and enumeration.
const CANDIDATE_PAIRS: &str = "GREATEST(0, LEAST(floor((ST_XMax(geom_tile) + k.mm + 20037508.342789244) / k.tw) + 1, $4::int)
                           - GREATEST(floor((ST_XMin(geom_tile) - k.mm + 20037508.342789244) / k.tw) - 1, $3::int) + 1)
               * GREATEST(0, LEAST(floor((20037508.342789244 - ST_YMin(geom_tile) + k.mm) / k.tw) + 1, $6::int)
                           - GREATEST(floor((20037508.342789244 - ST_YMax(geom_tile) - k.mm) / k.tw) - 1, $5::int) + 1)";
const TILE_GRID: &str = "CROSS JOIN (
               SELECT 40075016.685578488 / power(2.0, $1::float8) AS tw,
                      $2::float8 * (40075016.685578488 / power(2.0, $1::float8)) AS mm
           ) k";

const MIN_GRID_CELLS: i64 = 8192;

/// The default build only prunes when a bounded scan of an indexed source
/// shows that even padded candidate pairs cover little of the grid.
fn indexed_sparse_grid(src: PyramidSource, rect: &TileRect) -> Result<bool, spi::Error> {
    const MAX_ROWS: i32 = 1024;
    let cells = rect.cell_count();
    if cells < MIN_GRID_CELLS
        || !matches!(src.cfg.source_srs, 3857 | 4326)
        || src.cfg.build_rules.iter().any(|r| r.filter.is_some())
    {
        return Ok(false);
    }
    let eligible = Spi::get_one_with_args::<bool>(
        "SELECT c.relkind='r' AND NOT c.relhassubclass AND NOT c.relrowsecurity
           AND c.reltuples <= $3 AND EXISTS (
             SELECT FROM pg_catalog.pg_index i
             JOIN pg_catalog.pg_opclass op ON op.oid=i.indclass[0]
             JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=i.indkey[0]
             WHERE i.indrelid=c.oid AND i.indisvalid AND i.indisready AND i.indislive
               AND i.indpred IS NULL AND op.opcname='gist_geometry_ops_2d'
               AND a.attname=$2 AND a.attgenerated<>'v')
         FROM pg_catalog.pg_class c WHERE c.oid=pg_catalog.to_regclass($1)",
        &[
            src.source_table.into(),
            src.geom_column.into(),
            MAX_ROWS.into(),
        ],
    )? == Some(true);
    if !eligible {
        return Ok(false);
    }
    let sql = format!(
        r#"WITH bounded AS MATERIALIZED (
             SELECT ST_Transform("{geom}",3857) AS geom_tile FROM {table}
             WHERE "{geom}" IS NOT NULL LIMIT {limit}
           )
           SELECT count(*) <= {MAX_ROWS}
             AND COALESCE(sum({CANDIDATE_PAIRS}) FILTER (WHERE NOT ST_IsEmpty(geom_tile)), 0)
                 * 8 < $7::float8
           FROM bounded {TILE_GRID}"#,
        geom = src.geom_column,
        table = src.source_table,
        limit = MAX_ROWS + 1,
    );
    let mut args = Vec::from(candidate_args(rect, src.cfg));
    args.push((cells as f64).into());
    Spi::get_one_with_args(&sql, &args).map(|v| v == Some(true))
}

fn candidate_args(rect: &TileRect, cfg: &PyramidConfig) -> [pgrx::datum::DatumWithOid<'static>; 6] {
    [
        (rect.z as i32).into(),
        (cfg.tile_extend as f64 / cfg.tile_size as f64).into(),
        (rect.xmin as i32).into(),
        (rect.xmax as i32).into(),
        (rect.ymin as i32).into(),
        (rect.ymax as i32).into(),
    ]
}

/// Cheap one-pass prep stats: `(row_count, feature_tile_pairs_at_maxZoom)`. The
/// second value is exactly what the feature-driven path would enumerate at the
/// most favorable zoom (largest `R(z)`); comparing it to `R(maxZoom)` decides
/// whether the explode is ever worth it.
pub(crate) fn feature_driven_prep_stats(
    prepared: &crate::prepared::PreparedBuildSource,
    rect: &TileRect,
    cfg: &PyramidConfig,
) -> Result<(i64, i64), Box<dyn Error + Send + Sync>> {
    // Match the actual buffer + safety-pad expansion and clamp to the same
    // build rect. Unpadded envelope counts can underestimate work by 9x for
    // small features and accidentally select the slower strategy.
    let sql = format!(
        r#"SELECT json_build_array(
               count(*),
               LEAST(COALESCE(sum(
                 {CANDIDATE_PAIRS}
               ), 0)::numeric, 9223372036854775807::numeric)::bigint)::text
           FROM {table}
           {TILE_GRID}
           WHERE geom_tile IS NOT NULL AND NOT ST_IsEmpty(geom_tile)"#,
        table = prepared.table
    );
    let row: Option<String> = Spi::get_one_with_args(&sql, &candidate_args(rect, cfg))?;
    let s = row.ok_or("feature_driven_prep_stats returned no row")?;
    let arr: [i64; 2] = serde_json::from_str(&s)?;
    Ok((arr[0], arr[1]))
}

/// Decide whether feature-driven enumeration may run for this build, returning
/// `(allowed, row_count)`. It is allowed only when `featureDrivenEnum` is on,
/// `tileSRS=3857`, and the envelope explode at maxZoom enumerates **fewer**
/// feature-tile pairs than the full lattice `R(maxZoom)`. That single check
/// rules out both dense extents (every cell occupied) and a handful of
/// bbox-spanning features (whose explode alone rivals the lattice) — so turning
/// the knob on is always safe; at worst it falls back to prepared tile-major.
fn should_use_feature_driven(
    src: PyramidSource,
    prepared: &crate::prepared::PreparedBuildSource,
    bbox: Bbox,
) -> Result<(bool, i64), Box<dyn Error + Send + Sync>> {
    if !src.cfg.feature_driven_enum {
        return Ok((false, 0));
    }
    if !config_allows_feature_driven(src.cfg) {
        if src.cfg.tile_srs != 3857 {
            notice!(
                "geometry_pyramid: featureDrivenEnum=true requires tileSRS=3857; using prepared tile-major path"
            );
        }
        return Ok((false, 0));
    }

    let rect = build_rect(src.cfg, src.cfg.max_zoom, bbox);
    let (rows, pairs_at_maxzoom) = feature_driven_prep_stats(prepared, &rect, src.cfg)?;
    let r_maxzoom = rect.cell_count();

    if rows <= 0 || pairs_at_maxzoom >= r_maxzoom {
        notice!(
            "geometry_pyramid: featureDrivenEnum sparse check skipped — envelope explode ({} feature-tile pairs at maxZoom) is not below the full lattice R({})={}",
            pairs_at_maxzoom,
            src.cfg.max_zoom,
            r_maxzoom
        );
        return Ok((false, rows.max(0)));
    }

    notice!(
        "geometry_pyramid: featureDrivenEnum=true enabled for pyramid '{}' (R({})={} vs {} feature-tile pairs at maxZoom)",
        src.name,
        src.cfg.max_zoom,
        r_maxzoom,
        pairs_at_maxzoom
    );
    Ok((true, rows))
}

/// Per-zoom gate: `R(z) > C·rows`. See [`FEATURE_DRIVEN_MIN_FILL_RATIO`].
fn feature_driven_zoom_beneficial(rect: &TileRect, rows: i64) -> bool {
    rows > 0 && (rect.cell_count() as f64) > FEATURE_DRIVEN_MIN_FILL_RATIO * (rows as f64)
}

/// A few tiles can still be expensive when they simplify the same large geometry.
fn repeated_simplification_worthwhile(
    cfg: &PyramidConfig,
    rect: &TileRect,
    prepared: &crate::prepared::PreparedBuildSource,
) -> Result<bool, spi::Error> {
    // shortcut: calibrate larger rectangles and other build modes before widening the gate.
    if !config_allows_feature_driven(cfg)
        || !(2..=4).contains(&rect.cell_count())
        || cfg.simplify_pixels <= 0.0
        || cfg.effective_parallel() > 1
        || cfg.split_size > 0
        || cfg.tile_size_budget_bytes > 0
    {
        return Ok(false);
    }
    let rules = rules_clause_for_zoom(cfg, rect.z, RuleTarget::Prepared);
    let sql = format!(
        r#"WITH tiles AS MATERIALIZED (
             SELECT ST_TileEnvelope($1,x,y,margin => $2) AS geom
             FROM generate_series($3::int,$4::int) x
             CROSS JOIN generate_series($5::int,$6::int) y
           ), candidate_costs AS MATERIALIZED (
             SELECT ST_NPoints(prep_src.geom_tile) AS vertices,
                    (SELECT count(*) FROM tiles WHERE prep_src.geom_tile && tiles.geom) AS copies
             FROM {table} prep_src
             WHERE prep_src.geom_type IN ('LINESTRING','MULTILINESTRING','POLYGON','MULTIPOLYGON')
               {rules}
           )
           SELECT COALESCE(sum(vertices * (copies-1)) >= GREATEST(262144, sum(vertices)/8),false)
           FROM candidate_costs WHERE copies > 0"#,
        table = prepared.table,
    );
    Spi::get_one_with_args(&sql, &candidate_args(rect, cfg)).map(|v| v == Some(true))
}

/// Tippecanoe-style `--drop-densest-as-needed` loop. Build the zoom once,
/// then while any tile breaches the byte budget, wipe and rebuild with
/// tighter knobs (more simplification, larger minimum-feature size, lower
/// retention). Bounded by `max_tile_size_attempts`.
fn build_zoom_level_with_budget(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    path: BuildPath,
) -> Result<ZoomBuildResult, Box<dyn Error + Send + Sync>> {
    let cfg = src.cfg;
    let started = Instant::now();
    let z = rect.z;
    let pixel_m = cfg.pixel_size_m(z);
    let mut knobs = ZoomKnobs::from_config(cfg, z);
    let mut attempt: u32 = 0;

    loop {
        if attempt > 0 {
            // Re-build cleanly: wipe this zoom's tiles before re-inserting,
            // otherwise the (z,x,y) PK collides.
            Spi::run_with_args(
                &format!(r#"DELETE FROM ONLY {storage_table} WHERE z = $1"#),
                &[(z as i32).into()],
            )?;
        }

        run_zoom_strips(src, storage_table, rect, &knobs, path)?;

        let (tiles, total_bytes, max_tile_bytes) = zoom_stats(storage_table, z)?;
        notice!(
            "geometry_pyramid: pyramid '{}' z={} attempt={} -> {} tiles",
            src.name,
            z,
            attempt,
            tiles
        );
        let over_budget =
            cfg.tile_size_budget_bytes > 0 && max_tile_bytes > cfg.tile_size_budget_bytes;
        if !over_budget || attempt >= cfg.max_tile_size_attempts {
            if over_budget {
                warning!(
                    "geometry_pyramid: pyramid '{}' z={} still has a {}-byte tile after {} attempts (target {} bytes)",
                    src.name, z, max_tile_bytes, attempt + 1, cfg.tile_size_budget_bytes
                );
            }
            return Ok(ZoomBuildResult {
                z: rect.z,
                tiles,
                total_bytes,
                max_tile_bytes,
                build_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
                attempts: attempt + 1,
                knobs,
            });
        }

        // Pressure factor = √(overage). Square-rooted so each retry is a
        // measured tightening rather than a panic; the loop converges
        // geometrically across attempts.
        let factor = (max_tile_bytes as f64 / cfg.tile_size_budget_bytes as f64)
            .sqrt()
            .max(1.05);
        knobs.tighten(factor, pixel_m);
        notice!(
            "geometry_pyramid: pyramid '{}' z={} max_tile={} bytes > budget {} -> tighten x{:.2}",
            src.name,
            z,
            max_tile_bytes,
            cfg.tile_size_budget_bytes,
            factor
        );
        attempt += 1;
    }
}

/// Per-zoom tunable thresholds. Decoupled from `PyramidConfig` so the
/// budget retry loop can ratchet them per attempt without mutating cfg.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ZoomKnobs {
    pub(crate) simplify_tol_m: f64,
    pub(crate) min_area_m2: f64,
    pub(crate) min_len_m: f64,
    pub(crate) drop_threshold: f64,
}

impl ZoomKnobs {
    pub(crate) fn from_config(cfg: &PyramidConfig, z: u8) -> Self {
        let (a, l) = cfg.min_size_thresholds_m(z);
        Self {
            simplify_tol_m: cfg.simplify_tol_m(z),
            min_area_m2: a,
            min_len_m: l,
            drop_threshold: cfg.drop_threshold_at(z),
        }
    }

    /// Apply `factor > 1` worth of pressure. If a knob was disabled (0 or
    /// 1.0), it is bootstrapped to a 1-pixel baseline so the next factor
    /// has something to bite on.
    fn tighten(&mut self, factor: f64, pixel_m: f64) {
        self.simplify_tol_m = self.simplify_tol_m.max(pixel_m) * factor;
        self.min_len_m = self.min_len_m.max(pixel_m) * factor;
        self.min_area_m2 = self.min_len_m * self.min_len_m;
        self.drop_threshold = (self.drop_threshold / factor).clamp(0.0, 1.0);
    }
}

/// Read the bounds of a geometry or box aliased as `g`. A NULL extent returns
/// one NULL row so nested SPI lookups can distinguish an empty source.
pub(crate) fn bbox_from_query(
    inner_sql: &str,
    args: &[pgrx::datum::DatumWithOid],
) -> Result<Option<Bbox>, Box<dyn Error + Send + Sync>> {
    let sql = format!(
        "SELECT CASE WHEN g IS NOT NULL \
                THEN json_build_object('xmin', ST_XMin(g), 'ymin', ST_YMin(g), 'xmax', ST_XMax(g), 'ymax', ST_YMax(g))::text \
                ELSE NULL END \
         FROM ({inner_sql}) s"
    );
    let row: Option<String> = Spi::get_one_with_args(&sql, args)?;
    let Some(s) = row else { return Ok(None) };
    Ok(Some(serde_json::from_str(&s)?))
}

fn source_bbox(
    table: &str,
    geom_column: &str,
    tile_srs: i32,
) -> Result<Option<Bbox>, Box<dyn Error + Send + Sync>> {
    // Identifiers are validated by callers.
    let inner = format!(
        r#"SELECT ST_Extent(ST_Transform("{geom_column}", $1)) AS g
           FROM {table} WHERE "{geom_column}" IS NOT NULL"#
    );
    bbox_from_query(&inner, &[tile_srs.into()])
}

/// Run the chosen build path (baseline, prepared tile-major, feature-major
/// points, or feature-driven) for one tile rect. The single dispatch point
/// shared by the coordinator's inline path and the background workers, so a
/// worker strip is built byte-for-byte the way the coordinator would build it.
pub(crate) fn build_zoom_level_dispatch(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    path: BuildPath,
) -> Result<i64, spi::Error> {
    match path {
        BuildPath::Points(prepared) => build_zoom_level_prepared_points_feature_major(
            src,
            storage_table,
            rect,
            knobs,
            prepared,
        ),
        BuildPath::FeatureDriven(prepared) => {
            build_zoom_level_prepared_feature_driven(src, storage_table, rect, knobs, prepared)
        }
        BuildPath::Prepared(prepared) => {
            build_zoom_level_prepared(src, storage_table, rect, knobs, prepared)
        }
        BuildPath::Source => build_zoom_level(src, storage_table, rect, knobs),
    }
}

/// Below this many tile cells a zoom is too cheap to be worth worker spawn +
/// IPC; the coordinator builds it inline. Morton gridding targets the expensive
/// high-zoom levels where `R(z)` is large (the same regime feature-driven
/// engages), so the cheap shallow levels fall through to the coordinator.
const PARALLEL_MIN_CELLS: i64 = 64;

/// Divisions per axis for the Morton block grid: ~4 blocks per worker slot so
/// the interleaved block→worker assignment has enough granularity to balance a
/// clustered extent. `grid²` blocks total.
fn morton_grid(slots: usize) -> u32 {
    let target = (4 * slots) as f64;
    target.sqrt().ceil() as u32
}

/// Execute one zoom round, partitioning the rectangle into Morton (Z-order)
/// blocks and farming them to background workers when cfg.parallel > 1. Slot 0
/// always runs inline in the coordinator; a failed spawn degrades that slot to
/// inline execution. Each block is built via [`build_zoom_level_dispatch`], so
/// workers run the same fast prepared/feature-driven path the coordinator would
/// — clamped to their block's tile coordinates, which makes every (z,x,y) owned
/// by exactly one block (no overlap, no gap). Blocks are assigned to workers
/// **interleaved** in Morton order (block i → slot i mod slots) so a contiguous
/// dense core spreads across workers rather than landing on one. Returns
/// after all workers finish. The caller collects the authoritative zoom stats
/// once; per-block INSERT row counts need no full-zoom scans.
fn run_zoom_strips(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    path: BuildPath,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let workers = src.cfg.effective_parallel() - 1;
    let worker_source = match path {
        BuildPath::Source => Some((None, false)),
        BuildPath::Prepared(p) => Some((Some(&p.table), false)),
        BuildPath::FeatureDriven(p) => Some((Some(&p.table), true)),
        BuildPath::Points(_) => None,
    };
    let Some((prepared_table, feature_driven)) =
        worker_source.filter(|_| workers > 0 && rect.cell_count() > PARALLEL_MIN_CELLS)
    else {
        build_zoom_level_dispatch(src, storage_table, rect, knobs, path)?;
        return Ok(());
    };

    let slots = workers as usize + 1;
    // Baseline tile-major keeps its proven x-strip partition (it re-scans the
    // source per tile via LATERAL, so 2-D blocking buys it little). The prepared
    // and feature-driven fast paths scan the prepared table, so they use Morton
    // blocks: a cluster confined to a sub-region then balances across workers.
    let blocks = if prepared_table.is_some() {
        rect.split_morton(morton_grid(slots))
    } else {
        rect.split_x(4 * slots as u32)
    };
    let slots = slots.min(blocks.len());
    let mut jobs = Vec::new();
    let mut inline_strips: Vec<TileRect> = Vec::new();

    for slot in 0..slots {
        // Interleave in Morton order: slot s takes blocks s, s+slots, … so the
        // contiguous Morton run covering a dense core is split across slots.
        let chunk: Vec<TileRect> = blocks.iter().copied().skip(slot).step_by(slots).collect();
        if slot == 0 {
            inline_strips = chunk;
            continue;
        }
        // Use a process-unique index, not `slot`: slot numbers repeat every
        // zoom round, so a worker slow to start could otherwise read a job
        // file already overwritten by a later round.
        let filename =
            crate::worker::job_filename(std::process::id(), crate::worker::next_job_idx());
        let job = crate::worker::Job::new(crate::worker::WorkerMode::BuildStrips {
            pyramid_name: src.name.to_string(),
            storage_table: storage_table.to_string(),
            source_table: src.source_table.to_string(),
            geom_column: src.geom_column.to_string(),
            fid_column: src.fid_column.to_string(),
            config: Box::new(src.cfg.clone()),
            knobs: *knobs,
            strips: chunk.clone(),
            prepared_table: prepared_table.cloned(),
            feature_driven,
        })?;
        if let Some(worker) = crate::worker::WorkerJob::start(&filename, &job)? {
            jobs.push(worker);
        } else {
            notice!("geometry_pyramid: worker slot {slot} unavailable; running inline");
            inline_strips.extend(chunk);
        }
    }

    // Coordinator builds its own share while workers run.
    for strip in &inline_strips {
        build_zoom_level_dispatch(src, storage_table, strip, knobs, path)?;
    }

    crate::worker::wait_for(&mut jobs, src.cfg.build_timeout_ms)
}

pub(crate) fn effective_attributes_for_zoom(cfg: &PyramidConfig, z: u8) -> &[String] {
    for rule in &cfg.build_rules {
        if z >= rule.min_zoom && z <= rule.max_zoom {
            if let Some(attrs) = &rule.attr_fields {
                return attrs.as_slice();
            }
        }
    }
    cfg.attributes.as_slice()
}

fn is_projectable_attribute(col: &str) -> bool {
    let valid = !col.is_empty() && col.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    // The standalone Rust test executable has no PostgreSQL backend to emit a notice.
    #[cfg(not(test))]
    if !valid {
        notice!(
            "geometry_pyramid: attribute column {:?} is empty or has invalid characters; skipped",
            col
        );
    }
    valid
}

/// Short numeric aliases keep user fields distinct from every pipeline column, even
/// when the user's identifier already occupies all 63 bytes.
struct Attributes<'a>(Vec<(usize, &'a str)>);

impl<'a> Attributes<'a> {
    fn all(cfg: &'a PyramidConfig) -> Self {
        let fields = cfg.attributes.iter().chain(
            cfg.build_rules
                .iter()
                .filter_map(|r| r.attr_fields.as_ref())
                .flatten(),
        );
        let mut seen = HashSet::new();
        let mut columns = Vec::new();
        for field in fields {
            if seen.insert(field) && is_projectable_attribute(field) {
                columns.push((columns.len(), field.as_str()));
            }
        }
        Self(columns)
    }

    fn for_zoom(cfg: &'a PyramidConfig, z: u8) -> Self {
        let all = Self::all(cfg);
        if cfg
            .build_rules
            .iter()
            .all(|rule| rule.attr_fields.is_none())
        {
            return all;
        }
        let mut by_name: HashMap<_, _> = all.0.into_iter().map(|(i, col)| (col, i)).collect();
        Self(
            effective_attributes_for_zoom(cfg, z)
                .iter()
                .filter_map(|name| by_name.remove_entry(name.as_str()).map(|(col, i)| (i, col)))
                .collect(),
        )
    }

    fn source(&self, alias: &str) -> String {
        let mut sql = String::new();
        for (i, name) in &self.0 {
            write!(sql, r#", {alias}."{name}" AS "attr {i}""#).expect("write to String");
        }
        sql
    }

    fn internal(&self, alias: &str) -> String {
        let mut sql = String::new();
        for (i, _) in &self.0 {
            write!(sql, r#", {alias}."attr {i}""#).expect("write to String");
        }
        sql
    }

    fn output(&self, alias: &str) -> String {
        let mut sql = String::new();
        for (i, name) in &self.0 {
            write!(sql, r#", {alias}."attr {i}" AS "{name}""#).expect("write to String");
        }
        sql
    }
}

pub(crate) fn prepared_attribute_projections(cfg: &PyramidConfig, src_alias: &str) -> String {
    Attributes::all(cfg).source(src_alias)
}

fn source_sample_key(key: &str, fid_column: &str) -> String {
    let column = if key == "fid" { fid_column } else { key };
    format!(r#"src."{column}"::text"#)
}

pub(crate) fn sample_key_projections_for(cfg: &PyramidConfig, fid_column: &str) -> String {
    let mut s = String::new();
    for (rule_idx, rule) in cfg.build_rules.iter().enumerate() {
        if let Some(sample) = rule.sample.as_ref().filter(|sample| sample.rate < 100.0) {
            for (key_idx, key) in sample.key.iter().enumerate() {
                // Encoding casts to bigint, but sampling must retain e.g. "0007".
                let expr = source_sample_key(key, fid_column);
                write!(&mut s, ", {expr} AS _gp_sample_{rule_idx}_{key_idx}")
                    .expect("write to String");
            }
        }
    }
    s
}

/// LOD predicates and point-grid keep flags evaluated once in the prepared table.
pub(crate) fn rule_projections_for(cfg: &PyramidConfig) -> String {
    let mut s = String::new();
    for (k, rule) in cfg.build_rules.iter().enumerate() {
        if let Some(filter) = &rule.filter {
            write!(&mut s, r#", ({filter}) AS _gp_rule_{k}"#).expect("write to String");
        }
        if let Some(field) = rule.point_grid.as_ref().and_then(|g| g.keep_field.as_ref()) {
            write!(
                &mut s,
                r#", COALESCE(src."{field}",false) AS "grid keep {k}""#
            )
            .expect("write to String");
        }
    }
    s
}

/// Which side a per-zoom rule clause targets: the prepared table (precomputed
/// `_gp_rule_k` booleans) or the raw src table (the inline filter expr).
#[derive(Clone, Copy, Debug)]
pub(crate) enum RuleTarget<'a> {
    Prepared,
    Source {
        geom_column: &'a str,
        fid_column: &'a str,
    },
}

fn sample_key_expr(rule_idx: usize, key_idx: usize, key: &str, target: RuleTarget<'_>) -> String {
    match target {
        RuleTarget::Prepared => format!("prep_src._gp_sample_{rule_idx}_{key_idx}"),
        RuleTarget::Source { fid_column, .. } => source_sample_key(key, fid_column),
    }
}

fn sample_clause_for_rule(
    rule_idx: usize,
    sample: &crate::config::BuildRuleSample,
    target: RuleTarget<'_>,
) -> String {
    if sample.rate >= 100.0 {
        return String::new();
    }

    let threshold = sample.rate / 100.0;
    let keys = sample
        .key
        .iter()
        .enumerate()
        .map(|(key_idx, key)| sample_key_expr(rule_idx, key_idx, key, target))
        .collect::<Vec<_>>();
    let hash_input = if keys.len() == 1 {
        keys[0].clone()
    } else {
        format!("concat_ws('|', {})", keys.join(", "))
    };
    let hash = format!(
        "(abs(hashtextextended({hash_input}, 0::bigint)) % 1000000)::float8 / 1000000.0 < {threshold}"
    );
    if sample.geometry_types.is_empty() {
        return format!(" AND ({hash})");
    }

    let list = sample
        .geometry_types
        .iter()
        .map(|g| format!("'{g}'"))
        .collect::<Vec<_>>()
        .join(",");
    let geom_expr = match target {
        RuleTarget::Prepared => "prep_src.geom_type".to_string(),
        RuleTarget::Source { geom_column, .. } => format!(r#"GeometryType(src."{geom_column}")"#),
    };
    format!(" AND ({geom_expr} NOT IN ({list}) OR {hash})")
}

/// The ` AND …` clause restricting zoom `z` to features passing every rule whose
/// band covers `z`. Empty when no rule covers `z`. `Prepared` references the
/// precomputed `prep_src._gp_rule_k`; `src` inlines the raw filter (unqualified
/// columns resolve against the single src table in scope).
pub(crate) fn rules_clause_for_zoom(cfg: &PyramidConfig, z: u8, target: RuleTarget<'_>) -> String {
    let mut s = String::new();
    for (k, rule) in cfg.build_rules.iter().enumerate() {
        if z >= rule.min_zoom && z <= rule.max_zoom {
            if let Some(filter) = &rule.filter {
                match target {
                    RuleTarget::Prepared => {
                        write!(&mut s, " AND prep_src._gp_rule_{k}").expect("write to String")
                    }
                    RuleTarget::Source { .. } => {
                        write!(&mut s, " AND ({filter})").expect("write to String")
                    }
                }
            }
            if let Some(sample) = &rule.sample {
                s.push_str(&sample_clause_for_rule(k, sample, target));
            }
        }
    }
    s
}

fn source_candidate_sql(geom: &str, source_srs: i32, envelope: &str) -> String {
    match source_srs {
        3857 => format!("{geom} && {envelope}"),
        // Mercator is monotone over canonical WGS84 coordinates. Pad the
        // inverse window beyond the metre-scale float GiST box roundoff and
        // include wrapped longitudes. The exact tile-space test decides membership.
        4326 => format!(
            "({geom} && ST_Expand(ST_Transform({envelope},4326),0.0001)
            OR {geom} && ST_MakeEnvelope(180,-90,'Infinity'::float8,90,4326)
            OR {geom} && ST_MakeEnvelope('-Infinity'::float8,-90,-180,90,4326))
            AND ST_Transform({geom},3857) && {envelope}"
        ),
        // Four inverse-projected corners are not conservative for UTM or polar CRSs.
        _ => format!("ST_Transform({geom},3857) && {envelope}"),
    }
}

/// A region's candidate count bounds every child's final feature count.
/// Stop once the probe has found enough candidates to keep the region.
fn tile_candidates_sql(table: &str, geom: &str, srid: i32, min_candidates: u32) -> String {
    if min_candidates == 0 {
        return "generate_series($4::int,$5::int) xs(x)
                CROSS JOIN generate_series($6::int,$7::int) ys(y)
                CROSS JOIN LATERAL (SELECT xs.x,ys.y) t"
            .into();
    }
    let envelope = "ST_MakeEnvelope(
        ST_XMin(ST_TileEnvelope($1,r.xmin,r.ymax,margin => ($9::float8/$3::float8))),
        ST_YMin(ST_TileEnvelope($1,r.xmin,r.ymax,margin => ($9::float8/$3::float8))),
        ST_XMax(ST_TileEnvelope($1,r.xmax,r.ymin,margin => ($9::float8/$3::float8))),
        ST_YMax(ST_TileEnvelope($1,r.xmax,r.ymin,margin => ($9::float8/$3::float8))),3857)";
    let candidate = source_candidate_sql(geom, srid, envelope);
    let enough = if min_candidates == 1 {
        format!("EXISTS (SELECT FROM {table} src WHERE {candidate})")
    } else {
        format!(
            "(SELECT count(*) FROM (
        SELECT 1 FROM {table} src WHERE {candidate} LIMIT {min_candidates}
    ) bounded) >= {min_candidates}"
        )
    };
    format!(
        "(WITH RECURSIVE regions AS (
            SELECT r.* FROM (VALUES ($4::int,$5::int,$6::int,$7::int))
                r(xmin,xmax,ymin,ymax) WHERE {enough}
            UNION ALL
            SELECT r.* FROM regions n
            CROSS JOIN LATERAL (
                SELECT GREATEST(1,(n.xmax-n.xmin+2)/2) AS w,
                       GREATEST(1,(n.ymax-n.ymin+2)/2) AS h
            ) step
            CROSS JOIN LATERAL (VALUES (n.xmin),(n.xmin+step.w)) xs(x)
            CROSS JOIN LATERAL (VALUES (n.ymin),(n.ymin+step.h)) ys(y)
            CROSS JOIN LATERAL (
                SELECT x AS xmin,LEAST(x+step.w-1,n.xmax) AS xmax,
                       y AS ymin,LEAST(y+step.h-1,n.ymax) AS ymax
                WHERE x<=n.xmax AND y<=n.ymax AND (n.xmin<n.xmax OR n.ymin<n.ymax)
                OFFSET 0
            ) r
            WHERE {enough}
        ) SELECT xmin AS x,ymin AS y FROM regions WHERE xmin=xmax AND ymin=ymax) t"
    )
}

/// Shared by materialization and dynamic reads. The latter pass zero to skip
/// candidate pruning, including when the tile was deliberately deferred.
pub(crate) fn tile_pipeline_from_sql(
    src: PyramidSource,
    z: u8,
    min_candidates: u32,
    grid_points_only: bool,
) -> String {
    let cfg = src.cfg;
    let table = src.source_table;
    let geom_column = src.geom_column;
    let fid_column = src.fid_column;
    let attrs = Attributes::for_zoom(cfg, z);
    let attrs_inner = attrs.source("src");
    let rule_where = rules_clause_for_zoom(
        cfg,
        z,
        RuleTarget::Source {
            geom_column,
            fid_column,
        },
    );
    let keep = cfg
        .point_grid_at(z)
        .and_then(|(_, grid)| grid.keep_field.as_ref())
        .map(|field| format!(r#", COALESCE(src."{field}",false) AS "grid keep""#))
        .unwrap_or_default();
    let geom = format!(r#"src."{geom_column}""#);
    let candidate = source_candidate_sql(
        &geom,
        cfg.source_srs,
        "ST_TileEnvelope($1,t.x,t.y,margin => ($9::float8 / $3::float8))",
    );
    let tiles = tile_candidates_sql(table, &geom, cfg.source_srs, min_candidates);
    let projected = format!(
        r#"SELECT
                    CASE
                       WHEN $11::float8 > 0
                            AND GeometryType(src."{geom_column}") NOT IN ('POINT','MULTIPOINT')
                          THEN ST_SimplifyPreserveTopology(
                                 ST_Transform(src."{geom_column}", $8),
                                 $11::float8)
                       ELSE ST_Transform(src."{geom_column}", $8)
                    END AS gtile,
                    src."{fid_column}"::bigint AS fid
                    {attrs_inner}
                    {keep}
                 FROM {table} src
                 WHERE src."{geom_column}" IS NOT NULL
                   AND {candidate}{rule_where}
                 OFFSET 0"#
    );
    tile_major_pipeline(
        cfg,
        z,
        &tiles,
        &projected,
        "GeometryType(prep.gtile)",
        &attrs,
        grid_points_only,
    )
}

/// Prepared-build variant of the shared `FROM ... features` block. The source
/// rows have already been transformed into tile SRS and indexed on `geom_tile`,
/// so per-tile work can use a direct Web-Mercator envelope filter.
fn tile_pipeline_from_prepared_sql(
    cfg: &PyramidConfig,
    z: u8,
    prepared_table: &str,
    min_candidates: u32,
    grid_points_only: bool,
) -> String {
    let attrs = Attributes::for_zoom(cfg, z);
    let attrs_inner = attrs.internal("prep_src");
    let rule_where = rules_clause_for_zoom(cfg, z, RuleTarget::Prepared);
    let keep = cfg
        .point_grid_at(z)
        .filter(|(_, grid)| grid.keep_field.is_some())
        .map(|(i, _)| format!(r#", prep_src."grid keep {i}" AS "grid keep""#))
        .unwrap_or_default();
    let tiles = tile_candidates_sql(prepared_table, "src.geom_tile", 3857, min_candidates);
    let projected = format!(
        r#"SELECT
                    CASE
                       WHEN $11::float8 > 0
                            AND prep_src.geom_type NOT IN ('POINT','MULTIPOINT')
                          THEN ST_SimplifyPreserveTopology(prep_src.geom_tile, $11::float8)
                       ELSE prep_src.geom_tile
                    END AS gtile,
                    prep_src.geom_type,
                    prep_src.fid
                    {attrs_inner}
                    {keep}
                 FROM {prepared_table} prep_src
                 WHERE prep_src.geom_tile && ST_TileEnvelope(
                    $1, t.x, t.y, margin => ($9::float8 / $3::float8)
                 ){rule_where}
                 OFFSET 0"#
    );
    tile_major_pipeline(
        cfg,
        z,
        &tiles,
        &projected,
        "prep.geom_type",
        &attrs,
        grid_points_only,
    )
}

fn tile_major_pipeline(
    cfg: &PyramidConfig,
    z: u8,
    tiles: &str,
    projected: &str,
    geom_type: &str,
    attrs: &Attributes,
    grid_points_only: bool,
) -> String {
    let grid = cfg.point_grid_at(z).map(|(_, grid)| grid);
    let metadata = grid
        .map(|g| {
            let keep = if g.keep_field.is_some() {
                "prep.\"grid keep\""
            } else {
                "false"
            };
            if grid_points_only {
                format!(r#", {keep} AS "grid keep""#)
            } else {
                format!(
                    r#", {geom_type} IN ('POINT','POINTM') AS "grid point", {keep} AS "grid keep""#
                )
            }
        })
        .unwrap_or_default();
    // Keep the projected and clipped geometry in tuple slots so size tests,
    // membership checks and MVT aggregation cannot re-evaluate them.
    let attrs_outer = attrs.internal("prep");
    let clipped = format!(
        r#"SELECT ST_AsMVTGeom(prep.gtile, ST_TileEnvelope($1, t.x, t.y), $3, $9, true) AS geom,
                 prep.fid {attrs_outer} {metadata}
              FROM ({projected}) prep
              WHERE
                 ($12::float8 <= 0
                  OR {geom_type} NOT IN ('POLYGON','MULTIPOLYGON')
                  OR ST_Area(prep.gtile) >= $12::float8)
                 AND ($13::float8 <= 0
                      OR {geom_type} NOT IN ('LINESTRING','MULTILINESTRING')
                      OR ST_Length(prep.gtile) >= $13::float8)
                 AND ($14::float8 >= 1.0
                      OR {geom_type} NOT IN ('POINT','MULTIPOINT')
                      OR (abs(hashtextextended(prep.fid::text, 0::bigint)) % 1000000)::float8
                         / 1000000.0 < $14::float8)
              OFFSET 0"#
    );
    let rows = if let Some(grid) = grid {
        let attrs = attrs.internal("c");
        let pixels = grid.cell_pixels;
        let clipped_points = if grid_points_only {
            format!("({clipped}) c WHERE c.geom IS NOT NULL")
        } else {
            r#"clipped c WHERE c.geom IS NOT NULL AND c."grid point""#.into()
        };
        // Rank only encodable points so a clipped-out candidate cannot win a cell.
        let ranked = format!(
            r#"SELECT c.geom, c.fid {attrs}
               FROM (
                   SELECT c.*, rank() OVER (
                       PARTITION BY floor(ST_X(c.geom) / {pixels}), floor(ST_Y(c.geom) / {pixels})
                       ORDER BY c."grid keep" DESC, c.fid, ST_X(c.geom), ST_Y(c.geom)
                   ) AS "grid rank"
                   FROM {clipped_points}
               ) c
               WHERE c."grid keep" OR c."grid rank" = 1"#
        );
        if grid_points_only {
            ranked
        } else {
            format!(
                r#"WITH clipped AS MATERIALIZED ({clipped})
                   SELECT c.geom, c.fid {attrs}
                   FROM clipped c WHERE c.geom IS NOT NULL AND NOT c."grid point"
                   UNION ALL
                   {ranked}"#
            )
        }
    } else {
        clipped
    };
    let output = attrs.output("f");
    format!(
        r#"FROM {tiles} CROSS JOIN LATERAL ({rows}) f
        CROSS JOIN LATERAL (SELECT f.geom AS "tile geom", f.fid AS "tile id"{output}) features
        WHERE f.geom IS NOT NULL"#
    )
}

pub(crate) fn point_feature_major_pipeline_sql(
    prepared_table: &str,
    attrs_inner: &str,
    attrs_outer: &str,
    attrs_mvt: &str,
    rule_where: &str,
) -> String {
    format!(
        r#"WITH raw AS (
             SELECT
                (ST_X(prep_src.geom_tile) + 20037508.342789244)
                      / (40075016.685578488 / power(2.0, $1::float8)) AS tile_x,
                (20037508.342789244 - ST_Y(prep_src.geom_tile))
                      / (40075016.685578488 / power(2.0, $1::float8)) AS tile_y,
                prep_src.geom_tile,
                prep_src.fid
                {attrs_inner}
             FROM {prepared_table} prep_src
             WHERE prep_src.geom_type = 'POINT'
               AND NOT ST_IsEmpty(prep_src.geom_tile)
               AND ($14::float8 >= 1.0
                    OR (abs(hashtextextended(prep_src.fid::text, 0::bigint)) % 1000000)::float8
                       / 1000000.0 < $14::float8){rule_where}
             OFFSET 0
           ),
           features AS (
             SELECT
                gx AS x,
                gy AS y,
                ST_AsMVTGeom(raw.geom_tile,
                             ST_TileEnvelope($1, gx, gy),
                             $3, $9, true) AS geom,
                raw.fid
                {attrs_outer}
             FROM raw
             -- Enumerate only this point's buffer neighbours, not the bbox
             -- lattice. One extra MVT unit safely includes rounded boundary
             -- points; the identical tile-major bbox filter decides membership.
             CROSS JOIN LATERAL generate_series(
                GREATEST(ceil(raw.tile_x - ($9::float8 + 1) / $3)::int - 1, $4::int, 0),
                LEAST(floor(raw.tile_x + ($9::float8 + 1) / $3)::int, $5::int,
                      power(2.0, $1::float8)::int - 1)
             ) AS gx
             CROSS JOIN LATERAL generate_series(
                GREATEST(ceil(raw.tile_y - ($9::float8 + 1) / $3)::int - 1, $6::int, 0),
                LEAST(floor(raw.tile_y + ($9::float8 + 1) / $3)::int, $7::int,
                      power(2.0, $1::float8)::int - 1)
             ) AS gy
             WHERE raw.geom_tile && ST_TileEnvelope(
                $1, gx, gy, margin => ($9::float8 / $3::float8)
             )
             OFFSET 0
           ),
           grouped AS (
             SELECT f.x AS x, f.y AS y,
                    count(*) AS feature_count,
                    ST_AsMVT(mvt_features.*, $2, $3, 'tile geom', 'tile id') AS mvt
             FROM features f
             CROSS JOIN LATERAL (
                SELECT f.geom AS "tile geom", f.fid AS "tile id"
                {attrs_mvt}
             ) mvt_features
             WHERE f.geom IS NOT NULL
             GROUP BY f.x, f.y
           )"#
    )
}

/// Feature-driven candidate-tile pipeline — the all-geometry generalization of
/// [`point_feature_major_pipeline_sql`]. Each prepared feature derives its own
/// candidate tile range from its envelope, expanded by the same `margin=$9/$3`
/// the tile-major `&&` prefilter uses (plus a ±1 float-safety pad), explodes it
/// with `generate_series`, and clamps to the build rect (`$4..$7`). Every step
/// after that — per-zoom simplify, min-size + point-drop filters, `ST_AsMVTGeom`,
/// the `IS NOT NULL` membership test, `ST_AsMVT` — is identical to
/// [`tile_pipeline_from_prepared_sql`], so the emitted tile set is provably the
/// same. Per-feature work (simplify + min-size filters) runs once here, before
/// the explode, rather than once per overlapping cell as in the tile-major path.
///
/// The four attribute fragments project the optional attribute columns through
/// the CTE chain: `prep_src -> prepped -> kept -> features(f)`.
pub(crate) fn feature_driven_pipeline_sql(
    prepared_table: &str,
    attrs_inner: &str,
    attrs_from_prepped: &str,
    attrs_from_kept: &str,
    attrs_mvt: &str,
    rule_where: &str,
) -> String {
    format!(
        r#"WITH prepped AS (
             SELECT
                CASE
                   WHEN $11::float8 > 0
                        AND prep_src.geom_type NOT IN ('POINT','MULTIPOINT')
                      THEN ST_SimplifyPreserveTopology(prep_src.geom_tile, $11::float8)
                   ELSE prep_src.geom_tile
                END AS gtile,
                prep_src.geom_tile AS original,
                prep_src.geom_type,
                prep_src.fid
                {attrs_inner},
                floor((ST_XMin(prep_src.geom_tile) - k.mm + 20037508.342789244) / k.tw)::int - 1 AS tx0,
                floor((ST_XMax(prep_src.geom_tile) + k.mm + 20037508.342789244) / k.tw)::int + 1 AS tx1,
                floor((20037508.342789244 - ST_YMax(prep_src.geom_tile) - k.mm) / k.tw)::int - 1 AS ty0,
                floor((20037508.342789244 - ST_YMin(prep_src.geom_tile) + k.mm) / k.tw)::int + 1 AS ty1
             FROM {prepared_table} prep_src
             CROSS JOIN (
                SELECT 40075016.685578488 / power(2.0, $1::float8) AS tw,
                       ($9::float8 / $3::float8)
                       * (40075016.685578488 / power(2.0, $1::float8)) AS mm
             ) k
             WHERE prep_src.geom_tile IS NOT NULL
               AND NOT ST_IsEmpty(prep_src.geom_tile)
               -- Strip read-filter: skip features whose envelope cannot reach
               -- any tile in the build rect [$4..$5]x[$6..$7], so a parallel
               -- worker GiST-scans only its block instead of every feature. The
               -- envelope is the rect's tile span in metres, padded by the
               -- margin mm plus 2 tiles -- strictly wider than the explode's
               -- mm +/- 1 tile, so it is a provable superset of what the
               -- explode+clamp keeps (cannot drop a tile; the exact membership
               -- test still runs below). On the serial full-rect build it spans
               -- the whole bbox and excludes nothing.
               AND prep_src.geom_tile && ST_MakeEnvelope(
                     $4::float8 * k.tw - 20037508.342789244 - k.mm - 2 * k.tw,
                     20037508.342789244 - ($7::float8 + 1) * k.tw - k.mm - 2 * k.tw,
                     ($5::float8 + 1) * k.tw - 20037508.342789244 + k.mm + 2 * k.tw,
                     20037508.342789244 - $6::float8 * k.tw + k.mm + 2 * k.tw,
                     $8)
               AND ($14::float8 >= 1.0
                    OR prep_src.geom_type NOT IN ('POINT','MULTIPOINT')
                    OR (abs(hashtextextended(prep_src.fid::text, 0::bigint)) % 1000000)::float8
                       / 1000000.0 < $14::float8){rule_where}
             -- Prevent simplify from being pulled above candidate fanout.
             OFFSET 0
           ),
           kept AS (
             SELECT
                prepped.gtile, prepped.original,
                prepped.geom_type,
                prepped.fid
                {attrs_from_prepped},
                prepped.tx0, prepped.tx1, prepped.ty0, prepped.ty1
             FROM prepped
             WHERE
                ($12::float8 <= 0
                 OR prepped.geom_type NOT IN ('POLYGON','MULTIPOLYGON')
                 OR ST_Area(prepped.gtile) >= $12::float8)
                AND ($13::float8 <= 0
                     OR prepped.geom_type NOT IN ('LINESTRING','MULTILINESTRING')
                     OR ST_Length(prepped.gtile) >= $13::float8)
           ),
           features AS (
             SELECT
                gx AS x,
                gy AS y,
                ST_AsMVTGeom(kept.gtile, ST_TileEnvelope($1, gx, gy), $3, $9, true) AS geom,
                kept.fid
                {attrs_from_kept}
             FROM kept
             CROSS JOIN LATERAL
                generate_series(GREATEST(kept.tx0, $4::int), LEAST(kept.tx1, $5::int)) AS gx
             CROSS JOIN LATERAL
                generate_series(GREATEST(kept.ty0, $6::int), LEAST(kept.ty1, $7::int)) AS gy
             WHERE gx >= 0 AND gx < power(2.0, $1::float8)::int
               AND gy >= 0 AND gy < power(2.0, $1::float8)::int
               AND kept.original && ST_TileEnvelope($1,gx,gy,margin => ($9::float8/$3::float8))
             -- Sort and encode clipped tuples, never the original geometry.
             OFFSET 0
           ),
           grouped AS (
             SELECT f.x AS x, f.y AS y,
                    count(*) AS feature_count,
                    ST_AsMVT(mvt_features.*, $2, $3, 'tile geom', 'tile id') AS mvt
             FROM features f
             CROSS JOIN LATERAL (
                SELECT f.geom AS "tile geom", f.fid AS "tile id"
                {attrs_mvt}
             ) mvt_features
             WHERE f.geom IS NOT NULL
             GROUP BY f.x, f.y
           )"#
    )
}

/// Trust the geometry type modifier on ordinary tables to skip the mixed-row spool.
fn point_grid_source_is_point(src: PyramidSource, z: u8) -> Result<bool, spi::Error> {
    if src.cfg.point_grid_at(z).is_none() {
        return Ok(false);
    }
    Spi::get_one_with_args::<bool>(
        "SELECT EXISTS (
           SELECT FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
           WHERE c.oid=pg_catalog.to_regclass($1) AND c.relkind='r' AND NOT c.relhassubclass
             AND a.attname=$2 AND a.attnum>0 AND NOT a.attisdropped
             AND a.atttypid='geometry'::regtype AND a.atttypmod>=0
             AND postgis_typmod_type(a.atttypmod) IN ('Point','PointM','PointZ','PointZM'))",
        &[src.source_table.into(), src.geom_column.into()],
    )
    .map(|v| v == Some(true))
}

pub(crate) fn build_zoom_level(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
) -> Result<i64, spi::Error> {
    let cfg = src.cfg;
    // A view, foreign table or row policy can change between the probe and clip.
    let min_candidates = if cfg.split_size == 0 {
        u32::from(indexed_sparse_grid(src, rect)?)
    } else if Spi::get_one_with_args::<bool>(
        "SELECT c.relkind='r' AND NOT c.relhassubclass AND NOT c.relrowsecurity
             FROM pg_catalog.pg_class c WHERE c.oid=pg_catalog.to_regclass($1)",
        &[src.source_table.into()],
    )? == Some(true)
    {
        cfg.split_size
    } else {
        0
    };
    let grid_points_only = point_grid_source_is_point(src, rect.z)?;
    let pipeline = tile_pipeline_from_sql(src, rect.z, min_candidates, grid_points_only);
    insert_groups(src, storage_table, rect, knobs, tile_groups(&pipeline))
}

fn build_zoom_level_prepared(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    prepared: &crate::prepared::PreparedBuildSource,
) -> Result<i64, spi::Error> {
    let cfg = src.cfg;
    let grid_points_only = point_grid_source_is_point(src, rect.z)?;
    let pipeline = tile_pipeline_from_prepared_sql(
        cfg,
        rect.z,
        &prepared.table,
        cfg.split_size,
        grid_points_only,
    );
    insert_groups(src, storage_table, rect, knobs, tile_groups(&pipeline))
}

fn build_zoom_level_prepared_points_feature_major(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    prepared: &crate::prepared::PreparedBuildSource,
) -> Result<i64, spi::Error> {
    let cfg = src.cfg;
    let z = rect.z;
    let attrs = Attributes::for_zoom(cfg, z);
    let rule_where = rules_clause_for_zoom(cfg, z, RuleTarget::Prepared);
    let pipeline = point_feature_major_pipeline_sql(
        &prepared.table,
        &attrs.internal("prep_src"),
        &attrs.internal("raw"),
        &attrs.output("f"),
        &rule_where,
    );
    insert_groups(src, storage_table, rect, knobs, pipeline)
}

fn build_zoom_level_prepared_feature_driven(
    src: PyramidSource,
    storage_table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    prepared: &crate::prepared::PreparedBuildSource,
) -> Result<i64, spi::Error> {
    let cfg = src.cfg;
    let z = rect.z;
    let attrs = Attributes::for_zoom(cfg, z);
    let rule_where = rules_clause_for_zoom(cfg, z, RuleTarget::Prepared);
    let pipeline = feature_driven_pipeline_sql(
        &prepared.table,
        &attrs.internal("prep_src"),
        &attrs.internal("prepped"),
        &attrs.internal("kept"),
        &attrs.output("f"),
        &rule_where,
    );
    insert_groups(src, storage_table, rect, knobs, pipeline)
}

pub(crate) fn tile_args<'a>(
    src: PyramidSource<'a>,
    rect: &TileRect,
    knobs: &ZoomKnobs,
) -> [pgrx::datum::DatumWithOid<'a>; 14] {
    [
        (rect.z as i32).into(),
        src.name.into(),
        (src.cfg.tile_size as i32).into(),
        (rect.xmin as i32).into(),
        (rect.xmax as i32).into(),
        (rect.ymin as i32).into(),
        (rect.ymax as i32).into(),
        src.cfg.tile_srs.into(),
        (src.cfg.tile_extend as i32).into(),
        src.cfg.source_srs.into(),
        knobs.simplify_tol_m.into(),
        knobs.min_area_m2.into(),
        knobs.min_len_m.into(),
        knobs.drop_threshold.into(),
    ]
}

fn tile_groups(pipeline: &str) -> String {
    format!(
        "WITH grouped AS (SELECT t.x,t.y,count(*) AS feature_count,
             ST_AsMVT(features.*, $2, $3, 'tile geom', 'tile id') AS mvt {pipeline} GROUP BY t.x,t.y)"
    )
}

fn insert_groups(
    src: PyramidSource,
    table: &str,
    rect: &TileRect,
    knobs: &ZoomKnobs,
    groups: String,
) -> Result<i64, spi::Error> {
    let sql = format!("{groups} INSERT INTO {table} (z,x,y,format,srid,mvt)
        SELECT $1::smallint,x,y,'pbf',$8,mvt FROM grouped WHERE feature_count >= {} AND mvt IS NOT NULL",
        src.cfg.split_size);
    insert_tiles(&sql, &tile_args(src, rect, knobs))
}

/// SPI reports the rows this INSERT processed even without a RETURNING clause.
/// Unlike before/after table counts this is local to the command under workers.
fn insert_tiles(sql: &str, args: &[pgrx::datum::DatumWithOid]) -> Result<i64, spi::Error> {
    Spi::connect_mut(|client| client.update(sql, None, args).map(|rows| rows.len() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tighten_bootstraps_disabled_knobs() {
        // User had everything off (defaults): simplify_pixels=1.0 ON,
        // min_feature_size_px=0 OFF, drop_rate=1.0 OFF. After one tighten
        // round all three should exert pressure.
        let cfg = PyramidConfig::default();
        let mut knobs = ZoomKnobs::from_config(&cfg, 10);
        let pixel_m = cfg.pixel_size_m(10);
        let initial_tol = knobs.simplify_tol_m;
        assert!((knobs.min_area_m2).abs() < 1e-9);
        assert!((knobs.drop_threshold - 1.0).abs() < 1e-9);

        knobs.tighten(2.0, pixel_m);

        assert!(knobs.simplify_tol_m > initial_tol);
        assert!(knobs.min_len_m >= pixel_m * 2.0 - 1e-9);
        assert!(knobs.min_area_m2 > 0.0);
        assert!(knobs.drop_threshold < 1.0 && knobs.drop_threshold > 0.0);
    }

    #[test]
    fn tighten_geometric_per_attempt() {
        let cfg = PyramidConfig::default();
        let pixel_m = cfg.pixel_size_m(10);
        let mut knobs = ZoomKnobs::from_config(&cfg, 10);
        knobs.tighten(2.0, pixel_m);
        let after_one = knobs.simplify_tol_m;
        knobs.tighten(2.0, pixel_m);
        // Second tighten should multiply again, not be capped.
        assert!(
            knobs.simplify_tol_m > after_one * 1.5,
            "expected geometric growth, got {} -> {}",
            after_one,
            knobs.simplify_tol_m
        );
    }

    #[test]
    fn prepared_pipeline_reads_preprojected_geometry() {
        let cfg = PyramidConfig {
            attributes: vec!["kind".into()],
            ..Default::default()
        };
        let sql = tile_pipeline_from_prepared_sql(&cfg, 0, "_gp_prep_42", 0, false);

        assert!(sql.contains(r#"FROM _gp_prep_42 prep_src"#));
        assert!(sql.contains("prep_src.geom_tile && ST_TileEnvelope"));
        assert!(sql.contains("ST_SimplifyPreserveTopology(prep_src.geom_tile"));
        assert!(!sql.contains("ST_Transform"));
    }

    #[test]
    fn attribute_projections_can_target_aliases() {
        let cfg = PyramidConfig {
            attributes: vec!["kind".into(), "".into(), "invalid-name".into()],
            ..Default::default()
        };

        let attrs = Attributes::for_zoom(&cfg, 0);

        assert_eq!(attrs.source("src"), r#", src."kind" AS "attr 0""#);
        assert_eq!(attrs.internal("prep"), r#", prep."attr 0""#);
        assert_eq!(attrs.output("f"), r#", f."attr 0" AS "kind""#);
    }

    #[test]
    fn prepared_build_enabled_whenever_requested() {
        let off = PyramidConfig::default();
        assert!(!uses_prepared_build(&off));

        let single = PyramidConfig {
            prepared_build: true,
            parallel: 1,
            ..Default::default()
        };
        assert!(uses_prepared_build(&single));

        // PR4: prepared build is now parallel-agnostic — under parallel>1 the
        // table is committed and worker-visible so workers run the fast path.
        let parallel = PyramidConfig {
            prepared_build: true,
            parallel: 2,
            ..Default::default()
        };
        assert!(uses_prepared_build(&parallel));
    }

    #[test]
    fn feature_major_points_stays_single_backend() {
        // Feature-major points must NOT engage under parallel>1 (each worker
        // would re-scan the whole point set). It falls back to the strip-bounded
        // prepared/feature-driven path instead.
        let single = PyramidConfig {
            prepared_build: true,
            feature_major_points: true,
            parallel: 1,
            tile_srs: 3857,
            ..Default::default()
        };
        assert!(config_allows_feature_major_points(&single));

        let parallel = PyramidConfig {
            parallel: 2,
            ..single.clone()
        };
        assert!(!config_allows_feature_major_points(&parallel));
        // ...but prepared build itself stays on under parallel.
        assert!(uses_prepared_build(&parallel));
    }

    #[test]
    fn feature_driven_allowed_under_parallel() {
        // Feature-driven IS strip-bounded (its candidate-tile explode clamps to
        // the build rect), so it's allowed to run in parallel workers.
        let parallel = PyramidConfig {
            prepared_build: true,
            feature_driven_enum: true,
            parallel: 2,
            tile_srs: 3857,
            ..Default::default()
        };
        assert!(config_allows_feature_driven(&parallel));
    }

    #[test]
    fn feature_major_points_requires_prepared_single_backend_web_mercator() {
        let enabled = PyramidConfig {
            prepared_build: true,
            feature_major_points: true,
            parallel: 1,
            tile_srs: 3857,
            ..Default::default()
        };
        assert!(config_allows_feature_major_points(&enabled));

        let without_prepared = PyramidConfig {
            prepared_build: false,
            ..enabled.clone()
        };
        assert!(!config_allows_feature_major_points(&without_prepared));

        let parallel = PyramidConfig {
            parallel: 2,
            ..enabled.clone()
        };
        assert!(!config_allows_feature_major_points(&parallel));

        let non_web_mercator = PyramidConfig {
            tile_srs: 4326,
            ..enabled
        };
        assert!(!config_allows_feature_major_points(&non_web_mercator));
    }

    #[test]
    fn feature_major_requires_sufficient_max_zoom() {
        let min = crate::config::DEFAULT_FEATURE_MAJOR_MIN_ZOOM;

        // Shallow pyramids regress under feature-major; gate them out.
        let shallow = PyramidConfig {
            max_zoom: min - 1,
            ..Default::default()
        };
        assert!(!feature_major_zoom_sufficient(&shallow));

        let at_threshold = PyramidConfig {
            max_zoom: min,
            ..Default::default()
        };
        assert!(feature_major_zoom_sufficient(&at_threshold));

        // Default pyramids are deep (maxZoom 18), so feature-major stays enabled.
        assert!(feature_major_zoom_sufficient(&PyramidConfig::default()));

        // The knob can force feature-major on for shallow pyramids (e.g. tests).
        let forced = PyramidConfig {
            max_zoom: 2,
            feature_major_min_zoom: 0,
            ..Default::default()
        };
        assert!(feature_major_zoom_sufficient(&forced));
    }

    #[test]
    fn point_feature_major_pipeline_does_not_enumerate_bbox_tiles() {
        let sql = point_feature_major_pipeline_sql("_gp_prep_test", "", "", "", "");
        assert!(
            !sql.contains("generate_series($4::int, $5::int)"),
            "point feature-major path must not enumerate bbox tile cells"
        );
        assert!(sql.contains("ceil(raw.tile_x"));
        assert!(sql.contains("raw.geom_tile && ST_TileEnvelope"));
        assert!(sql.contains("ST_X(prep_src.geom_tile)"));
        assert!(sql.contains("GROUP BY f.x, f.y"));
    }

    #[test]
    fn feature_driven_gate_requires_sparse_lattice() {
        // Dense extent: few cells, many rows -> tile-major is as fast, skip.
        let dense = TileRect {
            z: 6,
            xmin: 0,
            ymin: 0,
            xmax: 4,
            ymax: 4,
        }; // 25 cells
        assert!(!feature_driven_zoom_beneficial(&dense, 1000));

        // Sparse / high zoom: R(z) >> rows -> feature-driven pays off.
        let sparse = TileRect {
            z: 14,
            xmin: 0,
            ymin: 0,
            xmax: 999,
            ymax: 999,
        }; // 1e6 cells
        assert!(feature_driven_zoom_beneficial(&sparse, 30));

        // Right at the crossover the gate stays closed (strict `>` C·rows).
        let at_ratio = TileRect {
            z: 6,
            xmin: 0,
            ymin: 0,
            xmax: 9,
            ymax: 9,
        }; // 100 cells
        assert!(!feature_driven_zoom_beneficial(&at_ratio, 50)); // 100 == 2*50

        // No rows -> never (avoids div-by-nothing and a pointless explode).
        assert!(!feature_driven_zoom_beneficial(&sparse, 0));
    }

    #[test]
    fn feature_driven_pipeline_derives_tiles_from_envelopes() {
        let sql = feature_driven_pipeline_sql("_gp_prep_test", "", "", "", "", "");
        // Derives a candidate tile range per feature from its envelope...
        assert!(sql.contains("ST_XMin(prep_src.geom_tile)"));
        assert!(sql.contains("ST_YMax(prep_src.geom_tile)"));
        // ...prefilters the scan to the build rect via a GiST && so a parallel
        // worker reads only its block (a provable superset of the explode)...
        assert!(sql.contains("prep_src.geom_tile && ST_MakeEnvelope("));
        // ...then explodes + clamps to the build rect ($4..$7), never the full
        // unconditional lattice the tile-major path enumerates.
        assert!(sql.contains("generate_series(GREATEST(kept.tx0, $4::int)"));
        assert!(sql.contains("LEAST(kept.tx1, $5::int)"));
        // ...and reuses the identical clip + membership test for equivalence.
        assert!(sql.contains("ST_AsMVTGeom(kept.gtile, ST_TileEnvelope($1, gx, gy)"));
        assert!(sql.contains("WHERE f.geom IS NOT NULL"));
        assert!(sql.contains("GROUP BY f.x, f.y"));
    }

    #[test]
    fn rule_projections_number_by_index() {
        let cfg = PyramidConfig::parse(
            r#"{"buildRules":[{"minZoom":0,"maxZoom":4,"filter":"a < 5"},
                              {"minZoom":5,"maxZoom":8,"filter":"b > 1"}]}"#,
        )
        .unwrap();
        let p = rule_projections_for(&cfg);
        assert!(p.contains("(a < 5) AS _gp_rule_0"), "got: {p}");
        assert!(p.contains("(b > 1) AS _gp_rule_1"), "got: {p}");
    }

    #[test]
    fn rule_projections_empty_when_no_rules() {
        assert_eq!(rule_projections_for(&PyramidConfig::default()), "");
    }

    #[test]
    fn effective_attributes_fall_back_to_global_attributes() {
        let cfg = PyramidConfig::parse(
            r#"{"attributes":["name","kind"],
                "buildRules":[{"minZoom":0,"maxZoom":4,"filter":"rank < 5"}]}"#,
        )
        .unwrap();
        assert_eq!(effective_attributes_for_zoom(&cfg, 2), ["name", "kind"]);
    }

    #[test]
    fn effective_attributes_use_rule_attr_fields() {
        let cfg = PyramidConfig::parse(
            r#"{"attributes":["name","kind","detail"],
                "buildRules":[{"minZoom":0,"maxZoom":4,"attrFields":["name"]}]}"#,
        )
        .unwrap();
        assert_eq!(effective_attributes_for_zoom(&cfg, 2), ["name"]);
        assert_eq!(
            effective_attributes_for_zoom(&cfg, 5),
            ["name", "kind", "detail"]
        );
    }

    #[test]
    fn attribute_projections_can_use_zoom_effective_attrs() {
        let cfg = PyramidConfig::parse(
            r#"{"attributes":["detail"],
                "buildRules":[{"minZoom":0,"maxZoom":4,"attrFields":["kind"]}]}"#,
        )
        .unwrap();
        let attrs = Attributes::for_zoom(&cfg, 2);
        assert_eq!(attrs.source("src"), r#", src."kind" AS "attr 1""#);
        assert_eq!(attrs.output("f"), r#", f."attr 1" AS "kind""#);
    }

    #[test]
    fn prepared_attribute_projection_includes_global_and_rule_attrs() {
        let cfg = PyramidConfig::parse(
            r#"{"attributes":["detail","","invalid-name"],
                "buildRules":[{"minZoom":0,"maxZoom":4,"attrFields":["kind"]}]}"#,
        )
        .unwrap();
        let inner = prepared_attribute_projections(&cfg, "src");
        assert_eq!(
            inner,
            r#", src."detail" AS "attr 0", src."kind" AS "attr 1""#
        );
    }

    #[test]
    fn sample_key_projection_preserves_fid_text_and_custom_keys() {
        let cfg = PyramidConfig::parse(
            r#"{"buildRules":[{"minZoom":0,"maxZoom":4,
                "sample":{"rate":25,"key":["fid","kind"]}}]}"#,
        )
        .unwrap();
        let inner = sample_key_projections_for(&cfg, "gid");
        assert!(inner.contains(r#"src."gid"::text AS _gp_sample_0_0"#));
        assert!(inner.contains(r#"src."kind"::text AS _gp_sample_0_1"#));
        assert!(!inner.contains(r#"src."fid"::text AS _gp_sample_0_0"#));
    }

    #[test]
    fn source_rules_clause_inlines_filter_and_sample() {
        let cfg = PyramidConfig::parse(
            r#"{"buildRules":[{"minZoom":0,"maxZoom":4,
                  "filter":"rank < 5",
                  "sample":{"rate":25,"key":["fid"],"geometryTypes":["POINT"]}}]}"#,
        )
        .unwrap();
        let clause = rules_clause_for_zoom(
            &cfg,
            2,
            RuleTarget::Source {
                geom_column: "geom",
                fid_column: "gid",
            },
        );
        assert!(clause.contains("AND (rank < 5)"));
        assert!(clause.contains(r#"GeometryType(src."geom") NOT IN ('POINT')"#));
        assert!(clause.contains(r#"hashtextextended(src."gid"::text"#));
        assert!(clause.contains("< 0.25"));
    }

    #[test]
    fn prepared_rules_clause_uses_rule_booleans_and_sample_keys() {
        let cfg = PyramidConfig::parse(
            r#"{"buildRules":[{"minZoom":0,"maxZoom":4,
                  "filter":"rank < 5",
                  "sample":{"rate":25,"key":["fid","kind"]}}]}"#,
        )
        .unwrap();
        let clause = rules_clause_for_zoom(&cfg, 2, RuleTarget::Prepared);
        assert!(clause.contains("AND prep_src._gp_rule_0"));
        assert!(clause.contains("prep_src._gp_sample_0_0"));
        assert!(clause.contains("prep_src._gp_sample_0_1"));
    }

    #[test]
    fn rules_clause_prepared_ands_covering_booleans() {
        let cfg = PyramidConfig::parse(
            r#"{"buildRules":[{"minZoom":0,"maxZoom":4,"filter":"a < 5"},
                              {"minZoom":3,"maxZoom":8,"filter":"b > 1"}]}"#,
        )
        .unwrap();
        assert_eq!(
            rules_clause_for_zoom(&cfg, 3, RuleTarget::Prepared),
            " AND prep_src._gp_rule_0 AND prep_src._gp_rule_1"
        );
        assert_eq!(
            rules_clause_for_zoom(&cfg, 6, RuleTarget::Prepared),
            " AND prep_src._gp_rule_1"
        );
        assert_eq!(rules_clause_for_zoom(&cfg, 10, RuleTarget::Prepared), "");
    }

    #[test]
    fn rules_clause_source_inlines_filter() {
        let cfg =
            PyramidConfig::parse(r#"{"buildRules":[{"minZoom":0,"maxZoom":4,"filter":"a < 5"}]}"#)
                .unwrap();
        assert_eq!(
            rules_clause_for_zoom(
                &cfg,
                2,
                RuleTarget::Source {
                    geom_column: "geom",
                    fid_column: "gid",
                },
            ),
            " AND (a < 5)"
        );
    }
}
