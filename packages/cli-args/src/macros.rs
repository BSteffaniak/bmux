//! Declarations: each argument, subcommand and value is written once, as a
//! field or variant with its documentation and builder calls; the macros
//! derive the command tree and the decoding from that one declaration.

/// Declares a struct whose fields are command-line arguments.
///
/// Each field is `name: Type [builder calls]`. The type decides the shape:
/// `bool` is a flag, `Option<T>` an optional value, `T` a required value
/// (unless it has a default), `Vec<T>` repeated values. The builder calls
/// apply to an [`Arg`](crate::Arg) whose id is the field name, e.g.
/// `[.long().global(true)]`; no calls makes a positional argument.
/// `[subcommand]` makes the field the selected subcommand
/// ([`SubcommandField`](crate::SubcommandField)); `[flatten]` includes
/// another [`Args`](crate::Args) struct. Doc comments become help.
#[macro_export]
macro_rules! args {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[doc = $doc:literal])*
                $fvis:vis $field:ident : $ty:ty [ $($decl:tt)* ]
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $( $(#[doc = $doc])* $fvis $field: $ty, )*
        }

        impl $crate::Args for $name {
            fn augment_args(cmd: $crate::Command) -> $crate::Command {
                // Each declaration builds in its own function so debug builds
                // keep one small stack frame per argument.
                $( let cmd = {
                    fn declare(cmd: $crate::Command) -> $crate::Command {
                        $crate::__field!(augment cmd, $field, $ty, [$($decl)*], [$($doc),*])
                    }
                    declare(cmd)
                }; )*
                cmd
            }

            fn from_matches(matches: &$crate::Matches) -> ::core::result::Result<Self, $crate::Error> {
                ::core::result::Result::Ok(Self {
                    $( $field: $crate::__field!(decode matches, $field, $ty, [$($decl)*]), )*
                })
            }
        }
    };
}

/// Declares an enum whose variants are subcommands.
///
/// Each variant is named in kebab case and documented by its doc comment;
/// its fields follow [`args!`](crate::args), and the bracket after it holds
/// builder calls on its [`Command`](crate::Command) (`[]` for none). A
/// tuple variant `Name(Type)` takes its arguments from an
/// [`Args`](crate::Args) type. `External(Vec<String>) [external]` accepts
/// any other subcommand, holding its name and arguments.
#[macro_export]
macro_rules! subcommands {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[doc = $doc:literal])*
                $variant:ident
                $( { $( $(#[doc = $fdoc:literal])* $field:ident : $fty:ty [ $($fdecl:tt)* ] ),* $(,)? } )?
                $( ( $tuple:ty ) )?
                [ $($vdecl:tt)* ]
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $(
                $(#[doc = $doc])*
                $variant
                $( { $( $(#[doc = $fdoc])* $field: $fty, )* } )?
                $( ( $tuple ) )?,
            )*
        }

        impl $crate::Subcommand for $name {
            fn augment_subcommands(cmd: $crate::Command) -> $crate::Command {
                // One function per variant keeps debug stack frames small.
                $(
                    let cmd = {
                        fn declare(cmd: $crate::Command) -> $crate::Command {
                            $crate::__variant!(augment cmd, $variant, [$($doc),*],
                                [ $( { $( [$($fdoc),*] $field : $fty [ $($fdecl)* ] ),* } )? $( ( $tuple ) )? ],
                                [ $($vdecl)* ])
                        }
                        declare(cmd)
                    };
                )*
                cmd
            }

            fn has_subcommand(name: &str) -> bool {
                false $( || $crate::__variant!(has $variant, name, [ $($vdecl)* ]) )*
            }

            fn from_subcommand(
                name: &str,
                matches: &$crate::Matches,
            ) -> ::core::result::Result<::core::option::Option<Self>, $crate::Error> {
                $(
                    if let ::core::option::Option::Some(value) = $crate::__variant!(decode $variant, name, matches,
                        [ $( { $( $field : $fty [ $($fdecl)* ] ),* } )? $( ( $tuple ) )? ],
                        [ $($vdecl)* ])
                    {
                        return ::core::result::Result::Ok(::core::option::Option::Some(value));
                    }
                )*
                ::core::result::Result::Ok(::core::option::Option::None)
            }
        }
    };
}

/// Declares an enum whose variants are the accepted values of an argument,
/// named in kebab case; variant doc comments become value help.
#[macro_export]
macro_rules! value_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $( $(#[doc = $doc:literal])* $variant:ident ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $( $(#[doc = $doc])* $variant, )*
        }

        impl $crate::ValueEnum for $name {
            fn variants() -> &'static [(Self, &'static str, &'static [&'static str])] {
                &[ $( (Self::$variant, stringify!($variant), &[$($doc),*]) ),* ]
            }
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __field {
    (augment $cmd:ident, $field:ident, $ty:ty, [subcommand], [$($doc:literal),*]) => {
        <$ty as $crate::SubcommandField>::augment($cmd)
    };
    (augment $cmd:ident, $field:ident, $ty:ty, [flatten], [$($doc:literal),*]) => {
        <$ty as $crate::Args>::augment_args($cmd)
    };
    (augment $cmd:ident, $field:ident, $ty:ty, [$($decl:tt)*], [$($doc:literal),*]) => {
        $cmd.arg(<$ty as $crate::Field>::declare(
            $crate::Arg::new(stringify!($field))
                .value_name_from_id()
                .doc(&[$($doc),*])
                $($decl)*
        ))
    };
    (decode $matches:ident, $field:ident, $ty:ty, [subcommand]) => {
        <$ty as $crate::SubcommandField>::decode($matches)?
    };
    (decode $matches:ident, $field:ident, $ty:ty, [flatten]) => {
        <$ty as $crate::Args>::from_matches($matches)?
    };
    (decode $matches:ident, $field:ident, $ty:ty, [$($decl:tt)*]) => {
        <$ty as $crate::Field>::decode($matches, $crate::__field!(id $field; $($decl)*))?
    };
    (id $field:ident; . id ( $id:expr ) $($rest:tt)*) => {
        $id
    };
    (id $field:ident; $first:tt $($rest:tt)*) => {
        $crate::__field!(id $field; $($rest)*)
    };
    (id $field:ident;) => {
        stringify!($field)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __variant {
    (augment $cmd:ident, $variant:ident, [$($doc:literal),*], [ ( $tuple:ty ) ], [external]) => {
        $cmd.allow_external_subcommands(true)
    };
    (augment $cmd:ident, $variant:ident, [$($doc:literal),*], [ $($body:tt)* ], [ $($vdecl:tt)* ]) => {
        $cmd.subcommand({
            let sub = $crate::Command::new($crate::kebab_case(stringify!($variant)))
                .doc(&[$($doc),*])
                $($vdecl)*;
            $crate::__variant!(fields sub, [ $($body)* ])
        })
    };
    (fields $sub:ident, [ { $( [$($fdoc:literal),*] $field:ident : $fty:ty [ $($fdecl:tt)* ] ),* } ]) => {{
        $( let $sub = {
            fn declare($sub: $crate::Command) -> $crate::Command {
                $crate::__field!(augment $sub, $field, $fty, [$($fdecl)*], [$($fdoc),*])
            }
            declare($sub)
        }; )*
        $sub
    }};
    (fields $sub:ident, [ ( $tuple:ty ) ]) => {
        <$tuple as $crate::Args>::augment_args($sub)
    };
    (fields $sub:ident, []) => {
        $sub
    };
    (has $variant:ident, $name:ident, [external]) => {
        false
    };
    (has $variant:ident, $name:ident, [ $($vdecl:tt)* ]) => {
        $crate::kebab_eq(stringify!($variant), $name)
    };
    (decode $variant:ident, $name:ident, $matches:ident, [ ( $tuple:ty ) ], [external]) => {
        $matches.values($crate::EXTERNAL_ID).is_some().then(|| {
            Self::$variant(
                ::core::iter::once($name.to_owned())
                    .chain($matches.values($crate::EXTERNAL_ID).unwrap_or_default().iter().cloned())
                    .collect(),
            )
        })
    };
    (decode $variant:ident, $name:ident, $matches:ident, [ $($body:tt)* ], [ $($vdecl:tt)* ]) => {
        if $crate::kebab_eq(stringify!($variant), $name) && $matches.values($crate::EXTERNAL_ID).is_none() {
            ::core::option::Option::Some($crate::__variant!(build $variant, $matches, [ $($body)* ]))
        } else {
            ::core::option::Option::None
        }
    };
    (build $variant:ident, $matches:ident, [ { $( $field:ident : $fty:ty [ $($fdecl:tt)* ] ),* } ]) => {
        Self::$variant { $( $field: $crate::__field!(decode $matches, $field, $fty, [$($fdecl)*]), )* }
    };
    (build $variant:ident, $matches:ident, [ ( $tuple:ty ) ]) => {
        Self::$variant(<$tuple as $crate::Args>::from_matches($matches)?)
    };
    (build $variant:ident, $matches:ident, []) => {
        Self::$variant
    };
}
