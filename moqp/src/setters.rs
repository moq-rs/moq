//! The methods `with_…` of the types that an application fills in.

/// Writes a method for each field: it takes the value, without the `Option` if the field has one,
/// and gives the whole back.
macro_rules! setters {
    ($($type:ident { $($method:ident($field:ident: $of:ty),)* })*) => {
        $(
            impl $type {
                $(
                    #[doc = concat!("Sets [`", stringify!($field), "`](Self::", stringify!($field), ").")]
                    #[must_use]
                    pub fn $method(mut self, $field: $of) -> Self {
                        self.$field = $field.into();
                        self
                    }
                )*
            }
        )*
    };
}
pub(crate) use setters;
