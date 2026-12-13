#![deny(unused_variables, private_bounds)]

use xlfn::prelude::*;
use xlfn::value::{FromExcel};
use xlfn::value::raw::{XlValueRef};

struct TestAddin;
#[excel_addin(name = "Eager Inputs", id = "eager-inputs")]
impl Addin for TestAddin {
    type SharedState = ();
    fn open(_: &OpenContext<Self>) -> OpenResult<Self> { Ok(Opened::new(())) }
}

mod facade {
    pub use xlfn as api;
}

#[derive(ExcelInputIdentity, ExcelPrepare)]
#[excel_input(crate = "facade::api")]
struct Positive(f64);
impl<'call> FromExcel<'call> for Positive {
    fn from_excel(value: XlValueRef<'call>, argument: xlfn::value::ArgumentName) -> XllResult<Self> {
        let number = f64::from_excel(value, argument)?;
        if number < 0.0 {
            return Err(XllError::input(argument, xlfn::error::InputError::OutOfRange));
        }
        Ok(Self(number))
    }
}
#[derive(ExcelInputIdentity)]
struct Shape<T> { values: Matrix<T>, label: XlString }
#[derive(ExcelInputIdentity)]
enum Choice<T> { Empty, Value(T), Named { value: T } }
#[derive(ExcelInputIdentity)]
struct Unit;
#[derive(ExcelInputIdentity)]
struct EmptyNamed {}
#[derive(ExcelInputIdentity)]
struct EmptyTuple();
#[derive(ExcelInputIdentity, ExcelPrepare)]
struct Generic<T>(T);
impl<'call, T: FromExcel<'call>> FromExcel<'call> for Generic<T> {
    fn from_excel(value: XlValueRef<'call>, argument: xlfn::value::ArgumentName) -> XllResult<Self> {
        T::from_excel(value, argument).map(Self)
    }
}

#[excel_function(name = "TEST.EAGER")]
fn eager(value: Positive) -> f64 { value.0 }
#[derive(ExcelInputIdentity)]
pub struct Tree(Vec<Self>);
#[derive(ExcelInputIdentity)]
struct Private(f64);
#[derive(ExcelInputIdentity)]
pub struct Public<T>(Private, T);
fn require_identity<T: xlfn::value::ExcelInputIdentity>() {}
fn require_preparation<'call, T: xlfn::value::PrepareExcel<'call>>() {}
fn main() { require_preparation::<Positive>(); require_preparation::<Generic<f64>>(); require_identity::<Tree>(); require_identity::<Public<f64>>(); }
