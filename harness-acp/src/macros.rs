/// Defines a thin wrapper struct around [`crate::AcpHarness`] with a fixed harness identity and
/// default adapter command.
///
/// The generated type implements [`Default`], [`t2code_harness::Harness`], and provides `new`,
/// `with_command`, `from_acp`, and `acp` constructors/accessors.
///
/// The optional `delete_fallback` names an `async fn(&AcpHarness, &str) -> anyhow::Result<()>`
/// that receives the thread id when the agent supports neither session deletion nor archiving.
#[macro_export]
macro_rules! define_acp_harness {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            id: $id:expr,
            display_name: $display_name:expr,
            default_command: $default_command:expr,
            default_args: [$($default_arg:expr),* $(,)?]
            $(, compact_action: $compact_action:path)?
            $(, delete_fallback: $delete_fallback:path)? $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug)]
        $vis struct $name {
            inner: $crate::AcpHarness,
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl $name {
            /// Creates a harness using its default ACP adapter command from `PATH`.
            #[must_use]
            pub fn new() -> Self {
                let default_args: &[&str] = &[$($default_arg),*];
                Self::with_command($default_command, default_args.iter().copied())
            }

            /// Creates a harness using a custom ACP adapter executable and arguments.
            #[must_use]
            pub fn with_command<I, S>(command: impl Into<::std::path::PathBuf>, args: I) -> Self
            where
                I: IntoIterator<Item = S>,
                S: Into<String>,
            {
                Self {
                    inner: $crate::AcpHarness::new(command)
                        .args(args)
                        .identity($id, $display_name),
                }
            }

            /// Wraps a preconfigured [`AcpHarness`]($crate::AcpHarness) with this harness identity.
            #[must_use]
            pub fn from_acp(harness: $crate::AcpHarness) -> Self {
                Self {
                    inner: harness.identity($id, $display_name),
                }
            }

            /// Returns the underlying [`AcpHarness`]($crate::AcpHarness).
            #[must_use]
            pub fn acp(&self) -> &$crate::AcpHarness {
                &self.inner
            }

        }

        #[$crate::__private::async_trait::async_trait]
        impl $crate::__private::t2code_harness::Harness for $name {
            fn id(&self) -> &'static str {
                self.inner.id()
            }

            fn display_name(&self) -> &'static str {
                self.inner.display_name()
            }

            #[allow(unreachable_code)]
            async fn compact(
                &self,
                session: &$crate::__private::t2code_harness::SessionHandle,
                context: $crate::__private::t2code_harness::CompactContext<'_>,
            ) -> $crate::__private::anyhow::Result<()> {
                $(return $compact_action(session, context).await;)?
                $crate::__private::anyhow::bail!(
                    "{} does not support conversation compaction",
                    self.display_name()
                )
            }

            fn is_installed(&self) -> bool {
                self.inner.is_installed()
            }

            async fn list_threads(
                &self,
                working_dir: &::std::path::Path,
            ) -> $crate::__private::anyhow::Result<
                Vec<$crate::__private::t2code_harness::HarnessThread>,
            > {
                self.inner.list_threads(working_dir).await
            }

            async fn list_models(
                &self,
                working_dir: &::std::path::Path,
            ) -> $crate::__private::anyhow::Result<
                $crate::__private::t2code_harness::ModelCatalog,
            > {
                self.inner.list_models(working_dir).await
            }

            async fn create_thread(
                &self,
                working_dir: &::std::path::Path,
                settings: &$crate::__private::t2code_harness::ModelSettings,
            ) -> $crate::__private::anyhow::Result<
                $crate::__private::t2code_harness::HarnessThread,
            > {
                self.inner.create_thread(working_dir, settings).await
            }

            #[allow(unreachable_code)]
            async fn delete_thread(
                &self,
                working_dir: &::std::path::Path,
                thread_id: &str,
            ) -> $crate::__private::anyhow::Result<()> {
                $(
                    return match self.inner.try_delete_thread(thread_id).await? {
                        $crate::DeleteSessionOutcome::Deleted => Ok(()),
                        $crate::DeleteSessionOutcome::Unsupported => {
                            $delete_fallback(&self.inner, thread_id).await
                        }
                    };
                )?
                self.inner.delete_thread(working_dir, thread_id).await
            }

            async fn load_thread(
                &self,
                working_dir: &::std::path::Path,
                thread_id: &str,
            ) -> $crate::__private::anyhow::Result<
                Vec<$crate::__private::t2code_harness::ThreadMessage>,
            > {
                self.inner.load_thread(working_dir, thread_id).await
            }

            async fn open_session(
                &self,
                working_dir: &::std::path::Path,
                thread_id: &str,
            ) -> $crate::__private::anyhow::Result<
                $crate::__private::t2code_harness::SessionHandle,
            > {
                self.inner.open_session(working_dir, thread_id).await
            }
        }
    };
}
