use super::*;

fn noop(_: Ctx, _: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async { Ok(()) })
}

#[test]
fn a_module_claiming_a_builtin_name_fails_registration() {
    let mut registry = Registry::new();
    register(&mut registry).expect("the built-ins register into an empty table");
    let error = registry
        .command("db check", "mine", noop)
        .expect_err("the name is taken by the built-in");
    assert_eq!(error.code(), timbre_kernel::failures::COMMAND_TAKEN);
    let mut registry = Registry::new();
    registry
        .command("db check", "mine", noop)
        .expect("the module registers first");
    let error = register(&mut registry).expect_err("the built-in collides");
    assert_eq!(error.code(), timbre_kernel::failures::COMMAND_TAKEN);
    let mut registry = Registry::new();
    registry
        .command("db vacuum", "mine", noop)
        .expect("a fresh name under `db` registers");
    register(&mut registry).expect("the built-ins fit around it");
}

#[test]
fn every_builtin_is_dispatchable_through_the_table() {
    let mut registry = Registry::new();
    register(&mut registry).expect("the built-ins register");
    let kernel = registry.finish(
        timbre_kernel::Logger::stdout(timbre_kernel::LogFilter::default()),
        std::sync::Arc::new(timbre_kernel::ThreadRuntime::new()),
    );
    for name in [
        "serve",
        "init",
        "health",
        "doctor",
        "status",
        "plugin",
        "logs",
        "bugreport",
        "help",
        "db",
        "db check",
        "db backup",
        "db prune",
    ] {
        let args: Vec<String> = name.split(' ').map(str::to_owned).collect();
        assert!(
            kernel.find_command(&args).is_some(),
            "`{name}` is dispatchable"
        );
    }
    let (_handler, rest) = kernel
        .find_command(&["db".to_owned(), "vacuum".to_owned()])
        .expect("the bare `db` name is the longest prefix");
    assert_eq!(rest, ["vacuum".to_owned()]);
}

#[test]
fn backfill_artwork_alias_dispatches_to_backfill_artwork_command() {
    fn record(ctx: Ctx, args: Vec<String>) -> BoxFuture<Fallible> {
        Box::pin(async move {
            ctx.say(format_args!("args={}", args.join(",")))?;
            Ok(())
        })
    }
    let mut registry = Registry::new();
    registry
        .command("backfill artwork", "backfill", record)
        .expect("register backfill artwork");
    let output = timbre_kernel::testing::Shared::default();
    let resources = timbre_kernel::Resources::new()
        .with(Arc::new(timbre_kernel::command::Output::new(Box::new(
            output.clone(),
        ))))
        .expect("output");
    let kernel = registry.finish_with_resources(
        timbre_kernel::Logger::stdout(timbre_kernel::LogFilter::default()),
        Arc::new(timbre_kernel::ThreadRuntime::new()),
        resources,
    );
    let ctx = Ctx::root(&kernel).for_cli();
    let args = vec![
        "backfill-artwork".to_owned(),
        "--limit".to_owned(),
        "5".to_owned(),
    ];
    timbre_kernel::block_on(dispatch(&ctx, &kernel, &args)).expect("dispatch succeeds");
    assert_eq!(output.text().trim(), "args=--limit,5");
}
