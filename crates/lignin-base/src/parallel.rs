/// Schedules work with Rayon when the `parallel` feature is enabled. Sequential builds, including
/// the default WebAssembly build, process items in order.
pub trait ParallelRuntime: Send + Sync + 'static {
    fn par_map<T, R, F>(&self, items: &[T], f: F) -> Vec<R>
    where
        T: Sync,
        R: Send,
        F: Fn(&T) -> R + Sync + Send;

    fn par_for_each<T, F>(&self, items: &[T], f: F)
    where
        T: Sync,
        F: Fn(&T) + Sync + Send;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultParallelRuntime;

impl ParallelRuntime for DefaultParallelRuntime {
    fn par_map<T, R, F>(&self, items: &[T], f: F) -> Vec<R>
    where
        T: Sync,
        R: Send,
        F: Fn(&T) -> R + Sync + Send,
    {
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items.par_iter().map(f).collect()
        }
        #[cfg(not(feature = "parallel"))]
        {
            items.iter().map(f).collect()
        }
    }

    fn par_for_each<T, F>(&self, items: &[T], f: F)
    where
        T: Sync,
        F: Fn(&T) + Sync + Send,
    {
        #[cfg(feature = "parallel")]
        {
            use rayon::prelude::*;
            items.par_iter().for_each(f);
        }
        #[cfg(not(feature = "parallel"))]
        {
            items.iter().for_each(f);
        }
    }
}

pub fn par_map<T, R, F>(items: &[T], f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync + Send,
{
    DefaultParallelRuntime.par_map(items, f)
}

pub fn par_for_each<T, F>(items: &[T], f: F)
where
    T: Sync,
    F: Fn(&T) + Sync + Send,
{
    DefaultParallelRuntime.par_for_each(items, f);
}

/// Preserve input order while giving each parallel task an independent read snapshot.
pub fn par_map_with<S, T, R, F>(state: S, items: &[T], f: F) -> Vec<R>
where
    S: Send + Clone,
    T: Sync,
    R: Send,
    F: Fn(&S, &T) -> R + Sync + Send,
{
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::*;
        items
            .par_iter()
            .map_with(state, |s, item| f(s, item))
            .collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        items.iter().map(|item| f(&state, item)).collect()
    }
}
