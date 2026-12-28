/// 跨平台并行调度抽象（原生默认启用 Rayon，wasm32 透明降级为顺序执行，规格 07 §2.4）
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
