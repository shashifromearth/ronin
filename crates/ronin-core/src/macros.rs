/// Declares a fieldless enum with one stable snake_case wire name per variant, plus `ALL`,
/// `as_str`, `Display` and a forgiving `FromStr` (case, `-`, `_` and spaces are ignored, so
/// `BugFix`, `bug-fix` and `bug_fix` all parse). Wire names are what config, CLI flags, storage
/// and the audit log use, so they must never change once shipped.
macro_rules! str_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $wire:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
            ::serde::Serialize, ::serde::Deserialize,
        )]
        $vis enum $name {
            $( $(#[$vmeta])* #[serde(rename = $wire)] $variant ),+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The stable wire name.
            pub const fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $wire),+ }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::RoninError;

            fn from_str(s: &str) -> ::std::result::Result<Self, Self::Err> {
                let wanted = $crate::macros::squash(s);
                Self::ALL
                    .iter()
                    .copied()
                    .find(|v| $crate::macros::squash(v.as_str()) == wanted)
                    .ok_or_else(|| {
                        $crate::RoninError::invalid_input(format!(
                            "unknown {} `{}` (expected one of: {})",
                            stringify!($name),
                            s,
                            Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                        ))
                    })
            }
        }
    };
}

pub(crate) fn squash(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}
