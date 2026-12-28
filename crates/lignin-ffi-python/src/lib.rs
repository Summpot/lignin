use pyo3::{exceptions::PyValueError, prelude::*};
lignin_ffi::export_handles!(pyclass, pymethods, new, [], PyErr, PyValueError::new_err);

use lignin_ffi::bind_views;
lignin_ffi::export_views!(bind_views [pyclass,pymethods,staticmethod,inline,PyErr,PyValueError::new_err]);

macro_rules! add_views {
    ([$module:ident] $lang:ident { $($class:ident $rust:ident $a:tt $b:tt $c:tt $d:tt $e:tt)* })=>{
        $($module.add_class::<$class>()?;)*
    };
}

#[pymodule]
fn lignin(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Workspace>()?;
    module.add_class::<WorkspaceSnapshot>()?;
    module.add_class::<AstNodeHandle>()?;
    module.add_class::<QuerySession>()?;
    lignin_ffi::export_views!(add_views[module]);
    Ok(())
}
