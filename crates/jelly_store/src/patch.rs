#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Patch<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

impl<T> Patch<T> {
    pub fn set_or_clear(value: Option<T>) -> Self {
        value.map_or(Self::Clear, Self::Set)
    }

    pub(crate) const fn is_touched(&self) -> bool {
        match self {
            Self::Keep => false,
            Self::Set(_) | Self::Clear => true,
        }
    }

    pub(crate) const fn value(&self) -> Option<T>
    where
        T: Copy,
    {
        match *self {
            Self::Set(value) => Some(value),
            Self::Keep | Self::Clear => None,
        }
    }
}
