//! Bazel-wired proof-of-concept crate reserved for future V8 experiments.

/// Returns the Bazel label for this proof-of-concept crate.
#[must_use]
pub fn bazel_target() -> &'static str {
    "//codex-rs/v8-poc:v8-poc"
}

/// Returns the embedded V8 version.
#[must_use]
pub fn embedded_v8_version() -> &'static str {
    v8::V8::get_version()
}

/// Returns whether the linked V8 library was built with the in-process sandbox.
#[must_use]
pub fn linked_v8_has_sandbox() -> bool {
    unsafe extern "C" {
        fn v8__V8__IsSandboxEnabled() -> bool;
    }

    // `rusty_v8` exposes this symbol for its own sandbox verification tests.
    unsafe { v8__V8__IsSandboxEnabled() }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use std::sync::Once;

    use super::bazel_target;

    fn uses_inline_typed_array_storage(length: usize, max_inline_size: usize) -> bool {
        max_inline_size != 0 && length <= max_inline_size
    }

    fn initialize_v8() {
        static INIT: Once = Once::new();

        INIT.call_once(|| {
            v8::V8::initialize_platform(v8::new_default_platform(0, false).make_shared());
            v8::V8::initialize();
        });
    }

    fn evaluate_expression(expression: &str) -> String {
        initialize_v8();

        let isolate = &mut v8::Isolate::new(Default::default());
        v8::scope!(let scope, isolate);

        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        evaluate_script(scope, expression).to_rust_string_lossy(scope)
    }

    fn evaluate_script<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        expression: &str,
    ) -> v8::Local<'s, v8::Value> {
        let source = v8::String::new(scope, expression).expect("expression should be valid UTF-8");
        let script = v8::Script::compile(scope, source, None).expect("expression should compile");
        script.run(scope).expect("expression should evaluate")
    }

    #[test]
    fn exposes_expected_bazel_target() {
        assert_eq!(bazel_target(), "//codex-rs/v8-poc:v8-poc");
    }

    #[test]
    fn sandbox_feature_matches_linked_v8() {
        assert_eq!(super::linked_v8_has_sandbox(), cfg!(feature = "sandbox"));
    }

    #[test]
    fn evaluates_integer_addition() {
        assert_eq!(evaluate_expression("1 + 2"), "3");
    }

    #[test]
    fn evaluates_string_concatenation() {
        assert_eq!(evaluate_expression("'hello ' + 'world'"), "hello world");
    }

    #[test]
    fn inline_typed_array_storage_respects_disabled_and_bounded_limits() {
        assert_eq!(
            [
                uses_inline_typed_array_storage(/*length*/ 0, /*max_inline_size*/ 0),
                uses_inline_typed_array_storage(/*length*/ 1, /*max_inline_size*/ 0),
                uses_inline_typed_array_storage(/*length*/ 0, /*max_inline_size*/ 64),
                uses_inline_typed_array_storage(/*length*/ 64, /*max_inline_size*/ 64),
                uses_inline_typed_array_storage(/*length*/ 65, /*max_inline_size*/ 64),
            ],
            [false, false, true, true, false]
        );
    }

    #[test]
    fn reads_typed_array_contents_with_the_compiled_binding_size() {
        initialize_v8();
        let isolate = &mut v8::Isolate::new(Default::default());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        for length in [0, 1, 63, 64, 65] {
            let expression = format!("new Uint8Array({length}).fill(90)");
            let value = evaluate_script(scope, &expression);
            let view = v8::Local::<v8::ArrayBufferView>::try_from(value).unwrap();
            let on_heap = uses_inline_typed_array_storage(length, v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP);
            // Check native placement before asking C++ to copy into storage:
            // stale size-zero bindings must fail here rather than abort in FFI.
            assert_eq!(view.has_buffer(), !on_heap, "byte length {length}");

            let mut storage = vec![0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
            let storage_ptr = storage.as_ptr();
            let contents = view.get_contents(&mut storage);
            assert_eq!(contents, vec![90; length], "byte length {length}");
            if on_heap {
                assert_eq!(contents.as_ptr(), storage_ptr);
            }
            // Reading inline contents copies bytes without promoting the view.
            assert_eq!(view.has_buffer(), !on_heap, "byte length {length}");
        }
    }

    #[test]
    fn typed_array_backing_store_promotion_survives_collection() {
        enum Promotion {
            Data,
            BackingStore,
        }

        initialize_v8();
        let isolate = &mut v8::Isolate::new(Default::default());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        for promotion in [Promotion::Data, Promotion::BackingStore] {
            let value = evaluate_script(scope, "new Uint8Array(64).fill(90)");
            let view = v8::Local::<v8::ArrayBufferView>::try_from(value).unwrap();
            let data = match promotion {
                Promotion::Data => view.data(),
                Promotion::BackingStore => {
                    view.get_backing_store().unwrap().data().unwrap().as_ptr()
                }
            };
            let backing_store = view.get_backing_store().unwrap();
            assert!(view.has_buffer());
            assert_eq!(backing_store.data().unwrap().as_ptr(), data);

            scope.low_memory_notification();

            assert_eq!(view.data(), data);
            assert_eq!(backing_store.data().unwrap().as_ptr(), data);
            assert_eq!(
                backing_store
                    .iter()
                    .map(std::cell::Cell::get)
                    .collect::<Vec<_>>(),
                vec![90; 64]
            );
        }
    }

    #[test]
    fn microtask_queue_runs_promises_across_collection_and_context_reassignment() {
        initialize_v8();
        let isolate = &mut v8::Isolate::new(Default::default());
        let queue = v8::MicrotaskQueue::new(isolate, v8::MicrotasksPolicy::Explicit);
        {
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let default_queue = context.get_microtask_queue().unwrap();
            context.set_microtask_queue(queue.as_ref());
            {
                let scope = &mut v8::ContextScope::new(scope, context);
                evaluate_script(
                    scope,
                    "globalThis.results = []; \
                     Promise.resolve(1).then(value => results.push(value)); \
                     (async () => { results.push(await Promise.resolve(2)); })();",
                );

                scope.low_memory_notification();
                assert_eq!(
                    evaluate_script(scope, "JSON.stringify(results)").to_rust_string_lossy(scope),
                    "[]"
                );
                queue.perform_checkpoint(scope);
                assert_eq!(
                    evaluate_script(scope, "JSON.stringify(results)").to_rust_string_lossy(scope),
                    "[1,2]"
                );
            }

            // V8 requires exiting the context before replacing its queue.
            // Keep the handle alive until the context releases its queue, for
            // both GC-rooted and uniquely owned queue storage.
            context.set_microtask_queue(default_queue);
            assert!(std::ptr::eq(
                context.get_microtask_queue().unwrap(),
                default_queue
            ));
        }
        drop(queue);
        isolate.low_memory_notification();
    }

    #[test]
    fn parses_crdtp_dispatchable_messages() {
        let cbor = v8::crdtp::json_to_cbor(br#"{"id":7,"method":"Runtime.evaluate","params":{}}"#)
            .expect("JSON should convert to CBOR");
        let dispatchable = v8::crdtp::Dispatchable::new(&cbor);

        assert!(dispatchable.ok());
        assert_eq!(dispatchable.call_id(), 7);
        assert_eq!(dispatchable.method(), b"Runtime.evaluate");
    }
}
