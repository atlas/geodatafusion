//! ST_SimplifyPreserveTopology.

use std::sync::LazyLock;

use arrow_array::{Array, Float64Array};
use arrow_schema::{DataType, FieldRef};
use datafusion::common::internal_err;
use datafusion::error::Result;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, ReturnFieldArgs, ScalarFunctionArgs, ScalarUDFImpl, Signature,
    Volatility,
};
use datafusion_macros::user_doc;
use geo_traits::GeometryTrait;
use geoarrow_array::GeoArrowArray;
use geos::{Geom, Geometry};
use wkt::Wkt;

use crate::error::GeoDataFusionResult;
use crate::udf::geos::util::{empty_like, from_geos, has_z, to_geos};
use crate::udf::native::accessors::is_empty::is_geometry_topologically_empty;
use crate::util::args::optional_float_arg;
use crate::util::field::{geometry_array, input_metadata, wkb_return_field};
use crate::util::kernel::{GeometryKernel, map_geometry_to_wkb};
use crate::util::signature::{Arg, coerce_args};

/// PostGIS: ST_SimplifyPreserveTopology(geometry geom, float8 tolerance). PostGIS doesn't name the
/// parameters.
static ARGUMENTS: &[&[Arg]] = &[&[Arg::Geometry, Arg::Float]];

static SIGNATURE: LazyLock<Signature> = LazyLock::new(|| {
    Signature::user_defined(Volatility::Immutable)
        .with_parameter_names(vec!["geom", "tolerance"])
        .expect("parameter names are valid for a user-defined signature")
});

/// Simplifies a geometry without changing its topology.
#[user_doc(
    doc_section(label = "Geometry Processing"),
    description = "Returns a simplified version of a geometry, using the Douglas-Peucker algorithm with a distance tolerance, but without creating invalid geometries: rings don't self-intersect or cross, and polygons keep their holes. Points are returned unchanged, and an empty input as it is. This function keeps Z and drops M.",
    syntax_example = "ST_SimplifyPreserveTopology(geom, tolerance)",
    argument(name = "geom", description = "geometry"),
    argument(name = "tolerance", description = "float8")
)]
#[derive(Debug, Eq, PartialEq, Hash)]
pub struct SimplifyPreserveTopology;

impl SimplifyPreserveTopology {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SimplifyPreserveTopology {
    fn default() -> Self {
        Self::new()
    }
}

impl ScalarUDFImpl for SimplifyPreserveTopology {
    fn name(&self) -> &str {
        "st_simplifypreservetopology"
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
        Ok(simplify_preserve_topology_impl(args)?)
    }

    fn documentation(&self) -> Option<&Documentation> {
        self.doc()
    }
}

fn simplify_preserve_topology_impl(args: ScalarFunctionArgs) -> GeoDataFusionResult<ColumnarValue> {
    let geometries = geometry_array(&args, 0)?;
    let kernel = SimplifyPreserveTopologyKernel {
        tolerance: optional_float_arg(&args, 1, 0.0)?,
    };
    let result = map_geometry_to_wkb(geometries.as_ref(), &kernel, &args.return_field)?;
    Ok(ColumnarValue::Array(result.to_array_ref()))
}

struct SimplifyPreserveTopologyKernel {
    tolerance: Float64Array,
}

impl GeometryKernel for SimplifyPreserveTopologyKernel {
    type Output = Wkt<f64>;

    fn eval(
        &self,
        geom: &impl GeometryTrait<T = f64>,
        row: usize,
    ) -> GeoDataFusionResult<Option<Wkt<f64>>> {
        // ST_SimplifyPreserveTopology is STRICT: SQL NULL in any argument gives SQL NULL.
        if self.tolerance.is_null(row) {
            return Ok(None);
        }
        // PostGIS returns EMPTY input unchanged, M included.
        if is_geometry_topologically_empty(geom) {
            return Ok(Some(empty_like(geom)));
        }
        // PostGIS keeps a Z from GEOS only when the input has Z.
        let want_z = has_z(geom);
        let tolerance = self.tolerance.value(row);
        let simplified = simplify(&to_geos(geom)?, tolerance)?;
        Ok(Some(from_geos(&simplified, want_z)?))
    }
}

/// `geom` simplified within `tolerance`, and valid if `geom` is. GEOS 3.12.1 removes a ring's
/// first point without a look at the polygon's holes, which can leave one outside its shell. A
/// smaller tolerance then keeps the polygon whole.
fn simplify(geom: &Geometry, tolerance: f64) -> GeoDataFusionResult<Geometry> {
    let simplified = geom.topology_preserve_simplify(tolerance)?;
    if simplified.is_valid()? || !geom.is_valid()? {
        return Ok(simplified);
    }
    let mut within = tolerance;
    for _ in 0..64 {
        within /= 2.0;
        let simplified = geom.topology_preserve_simplify(within)?;
        if simplified.is_valid()? {
            return Ok(simplified);
        }
    }
    Ok(Geom::clone(geom)?)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_a_hole_stays_in_its_shell_at_any_tolerance() {
        let geom =
            Geometry::new_from_wkt("POLYGON((0 0,30 0,30 30,0 30,0 0),(4 4,6 4,6 6,4 6,4 4))")
                .unwrap();
        for tolerance in [0.0, 1.0, 5.0, 12.5, 40.0, 1e6] {
            let simplified = simplify(&geom, tolerance).unwrap();
            assert!(simplified.is_valid().unwrap(), "{tolerance}");
            assert_eq!(
                simplified.get_num_interior_rings().unwrap(),
                1,
                "{tolerance}"
            );
        }
    }
}
