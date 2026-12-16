/// Defines a thin wrapper struct around [`crate::AcpHarness`] with a fixed harness identity and
/// default adapter command.
///
/// The generated type implements [`Default`], [`t2code_harness::Harness`], and provides `new`,
/// `with_command`, `from_acp`, and `acp` constructors/accessors.
///
/// The optional `elicitation_hooks` expression supplies an [`ElicitationHooks`](crate::ElicitationHooks)
/// struct for this adapter.
///
/// The optional `version_requirement` field accepts `any` when the upstream adapter version scheme
/// is unknown, or a `(major, minor, patch)` tuple for the oldest supported adapter version.
#[macro_export]
macro_rules! define_acp_harness {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            id: $id:expr,
            display_name: $display_name:expr,
            default_command: $default_command:expr,
            default_args: [$($default_arg:expr),* $(,)?]
            $(, hidden_tool_call_id_prefixes: [$($hidden_prefix:expr),* $(,)?])?
            $(, elicitation_hooks: $elicitation_hooks:expr)?
            $(, version_requirement: $version_requirement:tt)?
            $(, initialize_meta: $initialize_meta:expr)? $(,)?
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
                Self::from_acp($crate::AcpHarness::new(command).args(args))
            }

            /// Wraps a preconfigured [`AcpHarness`]($crate::AcpHarness) with this harness identity.
            #[must_use]
            pub fn from_acp(harness: $crate::AcpHarness) -> Self {
                let harness = harness.identity($id, $display_name);
                $(let harness = harness.with_elicitation_hooks($elicitation_hooks);)?
                $(let harness = harness.with_client_meta($initialize_meta);)?
                $(
                    let harness = harness
                        .with_version_requirement($crate::__acp_version_requirement!($version_requirement));
                )?
                let harness = harness $( $(.hide_tool_call_id_prefix($hidden_prefix))* )?;
                Self { inner: harness }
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

            fn is_installed(&self) -> bool {
                self.inner.is_installed()
            }

            fn version_requirement(
                &self,
            ) -> $crate::__private::t2code_harness::VersionRequirement {
                $crate::__private::t2code_harness::Harness::version_requirement(&self.inner)
            }

            async fn adapter_version(
                &self,
            ) -> Option<$crate::__private::t2code_harness::AdapterVersion> {
                $crate::__private::t2code_harness::Harness::adapter_version(&self.inner).await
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

            async fn archive_thread(
                &self,
                working_dir: &::std::path::Path,
                thread_id: &str,
            ) -> $crate::__private::anyhow::Result<()> {
                $crate::__private::t2code_harness::Harness::archive_thread(
                    &self.inner,
                    working_dir,
                    thread_id,
                )
                .await
            }

            async fn load_thread(
                &self,
                working_dir: &::std::path::Path,
                thread_id: &str,
            ) -> $crate::__private::anyhow::Result<$crate::__private::t2code_harness::LoadedThread> {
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

/// Expands a `define_acp_harness!` version declaration into an adapter version requirement.
#[doc(hidden)]
#[macro_export]
macro_rules! __acp_version_requirement {
    (any) => {
        $crate::__private::t2code_harness::VersionRequirement::Any
    };
    (($major:literal, $minor:literal, $patch:literal)) => {
        $crate::__private::t2code_harness::VersionRequirement::at_least($major, $minor, $patch)
    };
}
