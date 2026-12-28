use pyo3::{exceptions::PyValueError, prelude::*};
lignin_ffi::export_handles!(pyclass, pymethods, new, [], PyErr, PyValueError::new_err);

#[pymodule]
fn lignin(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Workspace>()?;
    module.add_class::<WorkspaceSnapshot>()?;
    module.add_class::<AstNodeHandle>()?;
    module.add_class::<QuerySession>()?;
    Ok(())
}
