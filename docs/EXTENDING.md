# Extending arc

You can add to what arc does today without changing arc itself. This page takes the routes in the order to try them, then covers editor support for `arcform.yaml`.

| You want to | Route |
|---|---|
| Reuse a whole piece of analysis | [Share a Protocol](#share-a-protocol) |
| Run your own code in one Protocol | [Carry a script in the Protocol](#carry-a-script-in-the-protocol) |
| Add a SQL function or file format | [Use a DuckDB extension](#use-a-duckdb-extension) |
| Add a step type that many Protocols need | [Propose an operator](#propose-an-operator) |

**Operator plug-ins are intended after arc 1.0.** arc's operators are compiled into it, so a Protocol cannot yet name one that somebody else publishes. We intend to support operators from other people, as plug-ins, after 1.0. There is no date or design yet, and the routes below are the ones to build on now.

## Share a Protocol

A Protocol is a folder: `arcform.yaml`, its SQL, and any charts and schemas beside them. Put it in a git repository and anyone with arc can run it.

One Protocol can also run another as a step. The [`run_protocol`](../operators/run_protocol/README.md) operator runs the other Protocol in a workspace of its own, passes in the files and parameters it declares, and brings back its declared outputs.

## Carry a script in the Protocol

The [`uv`](../operators/uv/README.md) operator runs a Python script kept in the Protocol's folder. The step pins the script by its SHA-256 and each package to an exact version, so a later run uses the same code. It also says what the script reads and writes, which places the step in the Protocol's graph. [`bun`](../operators/bun/README.md) does the same for JavaScript and TypeScript, and [`uvr`](../operators/uvr/README.md) for R, where the step also pins the version of R.

For another language or a command line tool, use a `command:` step. arc runs its line on [the shell built into arc](COMMAND_SHELL.md), and does not install the tool for you. Declare each program the line calls under the step's `preconditions:`, with a command that prints its version, or `arc run` refuses the Protocol before any step runs. Shell builtins and a few file utilities such as `cp` and `mkdir` need no declaration; [Allowed programs](COMMAND_SHELL.md#allowed-programs) lists them.

```yaml
steps:
  - name: tidy
    command: jq -c . in.json > out.json
    depends_on: [in.json]
    produces: [out.json]
    preconditions:
      - tool:
          name: jq
          version: '"$ARC_TOOL" --version'
```

A step with a `tool:` precondition is skipped on a later run when nothing arc tracks for it has changed: the command line, the program's version, and the files under `depends_on:` and `produces:`. arc cannot see which files a command touches, so list each one there. A changed file you leave out does not make the step run again.

If the step reads something that is not a file, such as a web address, add `- command: "false"` to its `preconditions:` so that it runs every time.

Neither is sandboxed. Both run on your machine, as you.

## Use a DuckDB extension

An extension suits work on values and rows that many people need: a function, an index, a file format.

- **DuckDB's own extensions**, such as `excel` and `spatial`, need no approval from arc.
- **Extensions from other people** must be on arc's [vetted list](VETTED_EXTENSIONS.md#the-list). arc accepts them from two sources: DuckDB's community extensions repository and Query.Farm's. `arc run` refuses a Protocol whose SQL installs any other extension.

Name the extension under the step's `extensions:` list, as [Declaring extensions on a step or hook](VETTED_EXTENSIONS.md#declaring-extensions-on-a-step-or-hook) shows. For one on the vetted list, `arc upgrade <name>` then installs its current build and records that build's SHA-256 in `arcform.yaml`, and a later run is refused if the installed build differs.

### Write an extension

Start from [DuckDB's extension template](https://github.com/duckdb/extension-template) and submit the result to [DuckDB's community extensions](https://duckdb.org/community_extensions/development). DuckDB builds it for each platform, signs it and serves it. That makes it available to everyone who uses DuckDB, and you can then nominate it for arc.

### Nominate an extension

An extension joins the list by passing four checks, which [Adding an extension](VETTED_EXTENSIONS.md#adding-an-extension) sets out in full:

1. Its licence, and those of the libraries it bundles, are permissive.
2. Its source serves a build for both `linux_amd64` and `osx_arm64`, for the DuckDB version arc is tested on.
3. A SQL statement runs it on data and checks the result, on both platforms.
4. It installs through DuckDB's signed `INSTALL` from one of the two sources above.

There are two ways to nominate one:

- **Open an [extension nomination](https://github.com/meridian-online/arcform/issues/new?template=extension-nomination.yml).** Give what you know. We can run the checks you cannot.
- **Send a pull request** that adds the entry to [`src/vetted_extensions.json`](../src/vetted_extensions.json) and the matching row to the list in `VETTED_EXTENSIONS.md`. A test fails when the two differ. Put the statement you ran, and its result on each platform, in the description.

You do not need to be the extension's author. An extension served from anywhere else needs a change to arc, so open a proposal first.

`shellfs` and `http_client` stay off the list. They run commands and make web requests from inside SQL, where arc cannot record, cache or test them. Use a `command:` step, or the [`http_fetch`](../operators/http_fetch/README.md) operator.

## Propose an operator

An operator is a step type built into arc, such as [`splink`](../operators/splink/README.md) or [`parquet_export`](../operators/parquet_export/README.md). `arc operator describe` lists them. Open an [operator or feature proposal](https://github.com/meridian-online/arcform/issues/new?template=proposal.yml) before you write any code. We look for three things:

- **It is general.** An operator takes its file names, columns, addresses and model from the step. One written for a single source or dataset is refused: the [`dlt`](../operators/dlt/README.md) operator already fetches from a paginated web API that the Protocol describes.
- **Many Protocols would use it, regularly.** Work that one Protocol needs belongs in that Protocol, as SQL or a script.
- **Nothing above already does it.** If a DuckDB extension can do the work, we prefer the extension.

If a maintainer agrees, [Operator descriptions and READMEs](ARCHITECTURE.md#operator-descriptions-and-readmes) says what each operator carries.

## Edit `arcform.yaml` in your editor

There is no official editor extension, and arc does not publish a JSON Schema for `arcform.yaml` yet, so an editor cannot complete its keys or check it as you type. These work today:

- **Check the file.** `arc protocol check .` loads `arcform.yaml` with the same loader as `arc run` and prints what is wrong, without running a step. It suits an editor task or a pre-commit hook.
- **Look up an operator.** `arc operator describe <name>` prints the JSON Schema of the operator's `with:` block.
- **Connect an assistant.** An editor whose AI assistant speaks the Model Context Protocol can use `arc mcp` to read, edit and run a Protocol. [Connect an agent to arc](https://meridian.online/docs/arcform/guides/connect-an-agent) has the settings.

You are welcome to build an editor extension of your own on the `arc` command line or `arc mcp`. Pin the arc version you test with, because both may change between minor versions before 1.0. We do not maintain or support extensions made by others.

Brightfield, Meridian's desktop app for Protocols, takes no code plug-ins.
