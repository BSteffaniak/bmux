//! Intrinsic objects of the realm.

use crate::heap::Heap;
use crate::object::{Object, ObjectKind};
use crate::value::Gc;

use super::Runtime;

macro_rules! intrinsics {
    ($($field:ident),* $(,)?) => {
        /// Well-known intrinsic objects.
        #[derive(Debug, Clone)]
        #[allow(missing_docs)]
        pub struct Intrinsics {
            $(pub $field: Gc,)*
            /// `(constructor, prototype)` per typed array kind, in [`crate::object::TaKind::ALL`] order.
            pub typed_arrays: [(Gc, Gc); 12],
        }

        impl Default for Intrinsics {
            fn default() -> Self {
                Self { $($field: Gc::new(0),)* typed_arrays: [(Gc::new(0), Gc::new(0)); 12] }
            }
        }

        impl Intrinsics {
            pub(crate) fn mark(&self, heap: &mut Heap) {
                $(heap.mark(self.$field);)*
                for (c, p) in self.typed_arrays {
                    heap.mark(c);
                    heap.mark(p);
                }
            }
        }
    };
}

intrinsics! {
    global,
    object_prototype,
    function_prototype,
    object,
    function,
    array,
    array_prototype,
    array_values,
    array_iterator_prototype,
    array_iterator_next,
    iterator_prototype,
    iterator,
    iterator_helper_prototype,
    wrap_for_valid_iterator_prototype,
    intl_collator_prototype,
    intl_fallback_holder,
    intl_date_time_format_prototype,
    intl_list_format_prototype,
    intl_number_format_prototype,
    intl_plural_rules_prototype,
    intl_relative_time_format_prototype,
    intl_segmenter_prototype,
    intl_segments_prototype,
    intl_segment_iterator_prototype,
    async_iterator_prototype,
    async_from_sync_iterator_prototype,
    string,
    string_prototype,
    string_iterator_prototype,
    number,
    number_prototype,
    boolean,
    boolean_prototype,
    symbol,
    symbol_prototype,
    bigint,
    bigint_prototype,
    error,
    error_prototype,
    type_error,
    type_error_prototype,
    range_error,
    range_error_prototype,
    reference_error,
    reference_error_prototype,
    syntax_error,
    syntax_error_prototype,
    eval_error,
    eval_error_prototype,
    uri_error,
    uri_error_prototype,
    aggregate_error,
    aggregate_error_prototype,
    map,
    map_prototype,
    map_iterator_prototype,
    set,
    set_prototype,
    set_iterator_prototype,
    weakmap,
    weakmap_prototype,
    weakset,
    weakset_prototype,
    promise,
    promise_prototype,
    generator_function,
    generator_function_prototype,
    generator_prototype,
    async_function,
    async_function_prototype,
    async_generator_function,
    async_generator_function_prototype,
    async_generator_prototype,
    regexp,
    regexp_prototype,
    regexp_string_iterator_prototype,
    date,
    date_prototype,
    proxy,
    eval,
    throw_type_error,
    array_buffer,
    array_buffer_prototype,
    shared_array_buffer,
    shared_array_buffer_prototype,
    data_view,
    data_view_prototype,
    typed_array,
    typed_array_prototype,
}

/// Creates all intrinsics and the global object.
pub fn init(rt: &mut Runtime) {
    // The two roots everything else hangs off.
    let op = rt.heap.alloc(Object::new(None, ObjectKind::Ordinary));
    rt.intrinsics.object_prototype = op;
    let fp = rt.heap.alloc(Object::new(
        Some(op),
        ObjectKind::Native(Box::new(crate::object::NativeFunction {
            imp: crate::object::NativeImpl::Builtin(|_, _, _, _| Ok(crate::Value::Undefined)),
            data: Vec::new(),
            constructor: false,
        })),
    ));
    rt.intrinsics.function_prototype = fp;
    let global = rt.heap.alloc(Object::new(Some(op), ObjectKind::Ordinary));
    rt.intrinsics.global = global;
    crate::builtins::install(rt);
    rt.scratch.clear();
}
