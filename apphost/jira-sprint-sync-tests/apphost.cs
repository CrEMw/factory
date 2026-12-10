#:package Aspire.Hosting.AppHost@17.0.0
#:package Aspire.Hosting.PostgreSQL@17.0.0

var builder = DistributedApplication.CreateBuilder(args);
var postgres = builder.AddPostgres("isolated-sql")
    .WithImage("pgvector/pgvector", "0.8.7-pg18-trixie");
var database = postgres.AddDatabase("factory-tests");
var services = Path.GetFullPath(Path.Combine(builder.AppHostDirectory, "..", "..", "services"));
foreach (var (name, selector) in new[]
{
    ("sprint-graph", "jira_sprint"),
    ("jira-http", "tracker::sprints::http_tests"),
    ("jira-oauth", "tracker_oauth::tests"),
})
{
    builder.AddExecutable(name, "cargo", services,
            "test", "--locked", "--offline", "-p", "hub", selector,
            "--", "--include-ignored", "--test-threads=1")
        .WithEnvironment("HUB_TEST_DB_URI", database.Resource.UriExpression)
        .WithEnvironment("HUB_MIGRATIONS", "baseline")
        .WithEnvironment("HTTP_PROXY", "http://127.0.0.1:9")
        .WithEnvironment("HTTPS_PROXY", "http://127.0.0.1:9")
        .WithEnvironment("ALL_PROXY", "http://127.0.0.1:9")
        .WithEnvironment("NO_PROXY", "127.0.0.1,localhost,::1")
        .WaitFor(database);
}
builder.Build().Run();
