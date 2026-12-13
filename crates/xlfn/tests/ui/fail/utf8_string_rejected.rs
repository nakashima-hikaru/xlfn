use xlfn::prelude::*;

struct TestAddin;

#[excel_addin(name = "UTF-8 Rejected", id = "utf8-rejected", category = "Test")]
impl Addin for TestAddin {
    type SharedState = ();
    type LifecycleState = ();
    type Error = XllError;
    type Layers = ();

    fn open(_: &OpenContext<Self>) -> OpenResult<Self> {
        Ok(Opened::new(()))
    }
}

#[excel_function]
fn takes_string(value: String) -> f64 {
    value.len() as f64
}

#[excel_function]
fn takes_str(value: &str) -> f64 {
    value.len() as f64
}

#[excel_function]
fn returns_string() -> String {
    String::new()
}

#[excel_function]
fn returns_str() -> &'static str {
    "hello"
}

fn main() {}
