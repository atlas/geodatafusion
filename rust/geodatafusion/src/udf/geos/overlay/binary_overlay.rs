//! The binary overlay functions: ST_Intersection, ST_Difference, ST_SymDifference and ST_Union.

use std::sync::LazyLock;

use arrow_array::{Array, Float64Array};
use arrow_schema::{DataType, FieldRef};
use datafusion::common::{exec_err, internal_err};
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion_macros::user_doc;
use geo_traits::GeometryTrait;
use geoarrow_array::GeoArrowArray;
use geos::{Geom, Geometry, GeometryTypes};
use wkt::Wkt;

use crate::error::GeoDataFusionResult;
use crate::udf::geos::util::{GeosColumn, from_geos, has_z, project, to_geos, unproject};
use crate::udf::native::accessors::is_empty::is_geometry_topologically_empty;
use crate::udf::native::util::best_srid::best_srid;
use crate::udf::native::util::geocentric_box::GeocentricBox;
use crate::util::args::optional_float_arg;
use crate::util::field::{
    common_metadata, geometries_from_array, geometry_array, input_metadata, wkb_return_field,
};
use crate::util::geography::{geography_argument, geography_metadata, is_geography};
use crate::util::kernel::{GeometryKernel, map_geometry_to_wkb};
use crate::util::owned::{OwnedColumn, to_owned_geometry};
use crate::util::signature::{Arg, coerce_args};
use crate::util::srid::{SRID_UNKNOWN, crs_to_srid};

/// PostGIS: ST_Intersection(geometry geom1, geometry geom2, float8 gridSize = -1), and the same
/// for ST_Difference, ST_SymDifference and ST_Union.
static ARGUMENTS: &[&[Arg]] = &[
    &[Arg::Geometry, Arg::Geometry],
    &[Arg::Geometry, Arg::Geometry, Arg::Float],
];

static SIGNATURE: LazyLock<Signature> = LazyLock::new(|| {
    Signature::user_defined(Volatility::Immutable)
        .with_parameter_names(vec!["geom1", "geom2", "gridSize"])
        .expect("parameter names are valid for a user-defined signature")
});

/// Returns a geometry representing the point-set intersection of two geometries: the portion of geom1 and geom2 they share.
#[user_doc(
    doc_section(label = "Overlay Functions"),
    description = "Returns a geometry representing the point-set intersection of two geometries: the portion of geom1 and geom2 they share. If the optional gridSize argument is given (and not negative), the inputs are snapped to a grid of that size and the result is computed on it. This function keeps Z and drops M. For geography, as in PostGIS, both are projected to the plane _ST_BestSRID chooses for the two, intersected there, and projected back to geom1's SRID, which takes the proj feature; there is no gridSize. Geometry with geography is cast to geography.",
    syntax_example = "ST_Intersection(geom1, geom2, gridSize)",
    argument(name = "geom1", description = "geometry"),
    argument(name = "geom2", description = "geometry"),
    argument(name = "gridSize", description = "float8")
)]
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct Intersection;

impl Intersection {
    pub fn new() -> Self {
        Self
    }
}

impl Default for Intersection {
    fn default() -> Self {
        Self::new()
    }
}

impl ScalarUDFImpl for Intersection {
    fn name(&self) -> &str {
        "st_intersection"
    }

    fn signature(&self) -> &Signature {
        &SIGNATURE
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        let (first, second) = (&args.arg_fields[0], &args.arg_fields[1]);
        // Geometry with geography is cast to geography.
        let metadata = if !is_geography(first) && is_geography(second) {
            let srid = crs_to_srid(input_metadata(first).crs()).unwrap_or(SRID_UNKNOWN);
            std::sync::Arc::new(geography_metadata(srid))
        } else {
            input_metadata(first)
        };
        Ok(wkb_return_field(self.name(), metadata))
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        coerce_args(self.name(), arg_types, ARGUMENTS)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if args.arg_fields[..2].iter().any(|field| is_geography(field)) {
            return Ok(geodetic_intersection_impl(self.name(), args)?);
        }
        Ok(overlay_impl(self.name(), args, Operation::Intersection)?)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.doc()
    }
}

/// Returns a geometry representing the part of geom1 that does not intersect geom2.
#[user_doc(
    doc_section(label = "Overlay Functions"),
    description = "Returns a geometry representing the part of geom1 that does not intersect geom2. If the optional gridSize argument is given (and not negative), the inputs are snapped to a grid of that size and the result is computed on it. This function keeps Z and drops M.",
    syntax_example = "ST_Difference(geom1, geom2, gridSize)",
    argument(name = "geom1", description = "geometry"),
    argument(name = "geom2", description = "geometry"),
    argument(name = "gridSize", description = "float8")
)]
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct Difference;

impl Difference {
    pub fn new() -> Self {
        Self
    }
}

impl Default for Difference {
    fn default() -> Self {
        Self::new()
    }
}

impl ScalarUDFImpl for Difference {
    fn name(&self) -> &str {
        "st_difference"
    }

    fn signature(&self) -> &Signature {
        &SIGNATURE
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(wkb_return_field(
            self.name(),
            input_metadata(&args.arg_fields[0]),
        ))
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        coerce_args(self.name(), arg_types, ARGUMENTS)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(overlay_impl(self.name(), args, Operation::Difference)?)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.doc()
    }
}

/// Returns a geometry representing the portions of geom1 and geom2 that do not intersect.
#[user_doc(
    doc_section(label = "Overlay Functions"),
    description = "Returns a geometry representing the portions of geom1 and geom2 that do not intersect. If the optional gridSize argument is given (and not negative), the inputs are snapped to a grid of that size and the result is computed on it. This function keeps Z and drops M.",
    syntax_example = "ST_SymDifference(geom1, geom2, gridSize)",
    argument(name = "geom1", description = "geometry"),
    argument(name = "geom2", description = "geometry"),
    argument(name = "gridSize", description = "float8")
)]
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct SymDifference;

impl SymDifference {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SymDifference {
    fn default() -> Self {
        Self::new()
    }
}

impl ScalarUDFImpl for SymDifference {
    fn name(&self) -> &str {
        "st_symdifference"
    }

    fn signature(&self) -> &Signature {
        &SIGNATURE
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(wkb_return_field(
            self.name(),
            input_metadata(&args.arg_fields[0]),
        ))
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        coerce_args(self.name(), arg_types, ARGUMENTS)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(overlay_impl(self.name(), args, Operation::SymDifference)?)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.doc()
    }
}

/// Returns the point-set union of two geometries.
#[user_doc(
    doc_section(label = "Overlay Functions"),
    description = "Returns a geometry representing the point-set union of two geometries. If one is empty, the other is returned unchanged. If the optional gridSize argument is given (and not negative), the inputs are snapped to a grid of that size and the result is computed on it. This function keeps Z and drops M. For the aggregate form, see ST_Union_Agg; the geometry[] form isn't supported.",
    syntax_example = "ST_Union(geom1, geom2, gridSize)",
    argument(name = "geom1", description = "geometry"),
    argument(name = "geom2", description = "geometry"),
    argument(name = "gridSize", description = "float8"),
    related_udf(name = "st_union_agg")
)]
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct Union;

impl Union {
    pub fn new() -> Self {
        Self
    }
}

impl Default for Union {
    fn default() -> Self {
        Self::new()
    }
}

impl ScalarUDFImpl for Union {
    fn name(&self) -> &str {
        "st_union"
    }

    fn signature(&self) -> &Signature {
        &SIGNATURE
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        internal_err!("return_field_from_args should be called instead")
    }

    fn return_field_from_args(&self, args: ReturnFieldArgs) -> Result<FieldRef> {
        Ok(wkb_return_field(
            self.name(),
            input_metadata(&args.arg_fields[0]),
        ))
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        coerce_args(self.name(), arg_types, ARGUMENTS)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        Ok(overlay_impl(self.name(), args, Operation::Union)?)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.doc()
    }
}

#[derive(Debug, Clone, Copy)]
enum Operation {
    Intersection,
    Difference,
    SymDifference,
    Union,
}

fn overlay_impl(
    name: &str,
    args: ScalarFunctionArgs,
    operation: Operation,
) -> GeoDataFusionResult<ColumnarValue> {
    common_metadata(name, &args, &[0, 1])?;
    let geometries = geometry_array(&args, 0)?;
    let kernel = OverlayKernel {
        operation,
        other: GeosColumn::try_new(&args.args[1], &args.arg_fields[1], args.number_rows)?,
        // A negative grid size means none, as in PostGIS.
        grid_size: optional_float_arg(&args, 2, -1.0)?,
    };
    let result = map_geometry_to_wkb(geometries.as_ref(), &kernel, &args.return_field)?;
    Ok(ColumnarValue::Array(result.to_array_ref()))
}

struct OverlayKernel {
    operation: Operation,
    other: GeosColumn,
    grid_size: Float64Array,
}

impl GeometryKernel for OverlayKernel {
    type Output = Wkt<f64>;

    fn eval(
        &self,
        geom: &impl GeometryTrait<T = f64>,
        row: usize,
    ) -> GeoDataFusionResult<Option<Wkt<f64>>> {
        // These functions are STRICT: SQL NULL in any argument gives SQL NULL.
        let Some((other, other_geos)) = self.other.get(row) else {
            return Ok(None);
        };
        // PostGIS keeps a Z from GEOS only when an input has Z.
        let want_z = has_z(geom) || has_z(other);
        if self.grid_size.is_null(row) {
            return Ok(None);
        }
        // PostGIS's shortcuts for EMPTY inputs return an input unchanged, M included.
        let (empty, other_empty) = (
            is_geometry_topologically_empty(geom),
            is_geometry_topologically_empty(other),
        );
        let shortcut = match self.operation {
            Operation::Intersection if other_empty => Some(other.clone()),
            Operation::Intersection if empty => Some(to_owned_geometry(geom)),
            Operation::Difference if empty || other_empty => Some(to_owned_geometry(geom)),
            Operation::SymDifference if other_empty => Some(to_owned_geometry(geom)),
            Operation::SymDifference if empty => Some(other.clone()),
            Operation::Union if empty => Some(other.clone()),
            Operation::Union if other_empty => Some(to_owned_geometry(geom)),
            _ => None,
        };
        if shortcut.is_some() {
            return Ok(shortcut);
        }
        let geom = to_geos(geom)?;
        let grid_size = self.grid_size.value(row);
        let result = overlay(&geom, other_geos, self.operation, grid_size)?;
        Ok(Some(from_geos(&result, want_z)?))
    }
}

/// The geography form of ST_Intersection: computed in the plane _ST_BestSRID chooses for both.
fn geodetic_intersection_impl(
    name: &str,
    args: ScalarFunctionArgs,
) -> GeoDataFusionResult<ColumnarValue> {
    if args.args.len() > 2 {
        return Ok(exec_err!("{name}: geography takes no gridSize")?);
    }
    let (first, first_field, srid) = geography_argument(name, &args, 0)?;
    let (second, second_field, _) = geography_argument(name, &args, 1)?;
    let geometries = geometries_from_array(&first.to_array(args.number_rows)?, &first_field)?;
    let kernel = GeodeticIntersectionKernel {
        other: OwnedColumn::try_new(&second, &second_field, args.number_rows)?,
        srid,
    };
    let result = map_geometry_to_wkb(geometries.as_ref(), &kernel, &args.return_field)?;
    Ok(ColumnarValue::Array(result.to_array_ref()))
}

struct GeodeticIntersectionKernel {
    other: OwnedColumn,
    /// The SRID of the result, geom1's.
    srid: i32,
}

impl GeometryKernel for GeodeticIntersectionKernel {
    type Output = Wkt<f64>;

    fn eval(
        &self,
        geom: &impl GeometryTrait<T = f64>,
        row: usize,
    ) -> GeoDataFusionResult<Option<Wkt<f64>>> {
        let Some(other) = self.other.get(row) else {
            return Ok(None);
        };
        // The planar function's shortcuts for EMPTY inputs, which projecting doesn't change.
        if is_geometry_topologically_empty(other) {
            return Ok(Some(to_owned_geometry(other)));
        }
        if is_geometry_topologically_empty(geom) {
            return Ok(Some(to_owned_geometry(geom)));
        }
        let want_z = has_z(geom) || has_z(other);
        let bounds = match (GeocentricBox::new(geom), GeocentricBox::new(other)) {
            (Some(a), Some(b)) => Some(a.union(&b)),
            (a, b) => a.or(b),
        };
        let planar = best_srid(bounds);
        let name = "st_intersection";
        let a = to_geos(&project(name, geom, self.srid, planar)?)?;
        let b = to_geos(&project(name, other, self.srid, planar)?)?;
        let result = from_geos(&a.intersection(&b)?, want_z)?;
        Ok(Some(unproject(name, &result, planar, self.srid)?))
    }
}

fn overlay(
    geom: &Geometry,
    other: &Geometry,
    operation: Operation,
    grid_size: f64,
) -> GeoDataFusionResult<Geometry> {
    if is_collection(geom)? || is_collection(other)? {
        return overlay_by_parts(geom, other, operation, grid_size);
    }
    let snapped = grid_size >= 0.0;
    Ok(match operation {
        Operation::Intersection if snapped => geom.intersection_prec(other, grid_size)?,
        Operation::Intersection => geom.intersection(other)?,
        Operation::Difference if snapped => geom.difference_prec(other, grid_size)?,
        Operation::Difference => geom.difference(other)?,
        Operation::SymDifference if snapped => geom.sym_difference_prec(other, grid_size)?,
        Operation::SymDifference => geom.sym_difference(other)?,
        Operation::Union if snapped => geom.union_prec(other, grid_size)?,
        Operation::Union => geom.union(other)?,
    })
}

fn is_collection(geom: &impl Geom) -> GeoDataFusionResult<bool> {
    Ok(geom.geometry_type()? == GeometryTypes::GeometryCollection)
}

/// `geom`, or each member of it where it is a GEOMETRYCOLLECTION, nested ones too, but for
/// empty ones, which a union keeps.
fn parts(geom: &impl Geom, into: &mut Vec<Geometry>) -> GeoDataFusionResult<()> {
    if geom.is_empty()? {
        return Ok(());
    }
    if !is_collection(geom)? {
        into.push(Geom::clone(geom)?);
        return Ok(());
    }
    for n in 0..geom.get_num_geometries()? {
        parts(&geom.get_geometry_n(n)?, into)?;
    }
    Ok(())
}

/// An overlay with a GEOMETRYCOLLECTION, as a set of points like any other. GEOS overlays
/// the members of each dimension apart, and so keeps a point of one input that lies on a line
/// or in a polygon of the other.
fn overlay_by_parts(
    geom: &Geometry,
    other: &Geometry,
    operation: Operation,
    grid_size: f64,
) -> GeoDataFusionResult<Geometry> {
    let (mut of, mut with) = (Vec::new(), Vec::new());
    parts(geom, &mut of)?;
    parts(other, &mut with)?;
    let left_of = |of: &[Geometry], with: &[Geometry]| -> GeoDataFusionResult<Vec<Geometry>> {
        of.iter()
            .map(|part| {
                let part = Geom::clone(part)?;
                with.iter().try_fold(part, |left, taken| {
                    overlay(&left, taken, Operation::Difference, grid_size)
                })
            })
            .collect()
    };
    let made = match operation {
        Operation::Union => of.into_iter().chain(with).collect(),
        Operation::Difference => left_of(&of, &with)?,
        Operation::SymDifference => {
            let mut made = left_of(&of, &with)?;
            made.extend(left_of(&with, &of)?);
            made
        }
        Operation::Intersection => {
            let mut made = Vec::with_capacity(of.len() * with.len());
            for part in &of {
                for shared in &with {
                    made.push(overlay(part, shared, Operation::Intersection, grid_size)?);
                }
            }
            made
        }
    };
    // What is made of two lines can be a collection of points and lines.
    let mut whole = Vec::with_capacity(made.len());
    for part in &made {
        parts(part, &mut whole)?;
    }
    let whole = Geometry::create_geometry_collection(whole)?;
    Ok(if grid_size >= 0.0 {
        whole.unary_union_prec(grid_size)?
    } else {
        whole.unary_union()?
    })
}

#[cfg(test)]
mod test {
    use datafusion::prelude::SessionContext;

    use super::*;
    use crate::udf::native::io::GeomFromText;
    use crate::util::test::assert_wkb_output;

    #[tokio::test]
    async fn test_overlay_returns_wkb_with_input_crs() {
        let ctx = SessionContext::new();
        ctx.register_udf(Intersection.into());
        ctx.register_udf(GeomFromText::new().into());

        let sql = "SELECT ST_Intersection(ST_GeomFromText('POINT(1 1)', 4326), \
                   ST_GeomFromText('MULTIPOINT((1 1),(2 2))', 4326))";
        assert_wkb_output(&ctx, sql, 4326).await;
    }

    #[test]
    fn test_a_collection_is_overlaid_as_one_set_of_points() {
        let road = "GEOMETRYCOLLECTION(POINT(5 5),LINESTRING(0 0,20 20),\
                    POLYGON((30 30,40 30,40 40,30 30)))";
        for (a, operation, b, expected) in [
            ("POINT(1 1)", Operation::Difference, road, "POINT EMPTY"),
            ("POINT(1 2)", Operation::Difference, road, "POINT(1 2)"),
            (
                "LINESTRING(0 0,30 30)",
                Operation::Difference,
                road,
                "LINESTRING(20 20,30 30)",
            ),
            ("POINT(1 1)", Operation::Intersection, road, "POINT(1 1)"),
            (
                "POINT(35 32)",
                Operation::Intersection,
                road,
                "POINT(35 32)",
            ),
            (
                "POINT(1 1)",
                Operation::SymDifference,
                "GEOMETRYCOLLECTION(POINT(5 5),LINESTRING(0 0,20 20))",
                "LINESTRING(0 0,20 20)",
            ),
            // Two parts share nothing, and leave nothing behind.
            (
                "LINESTRING(0 0,10 0)",
                Operation::Intersection,
                road,
                "POINT(0 0)",
            ),
            (
                road,
                Operation::Union,
                "POINT(1 1)",
                "GEOMETRYCOLLECTION(LINESTRING(0 0,20 20),POLYGON((30 30,40 30,40 40,30 30)))",
            ),
        ] {
            let read = |text: &str| Geometry::new_from_wkt(text).unwrap();
            let mut made = overlay(&read(a), &read(b), operation, -1.0).unwrap();
            let mut expected = read(expected);
            let same = (made.is_empty().unwrap() && expected.is_empty().unwrap()) || {
                made.normalize().unwrap();
                expected.normalize().unwrap();
                made.to_wkt().unwrap() == expected.to_wkt().unwrap()
            };
            assert!(same, "{a} and {b}: {}", made.to_wkt().unwrap());
        }
    }
}
