# Installation

ryjin ships as a standalone native wheel containing the `ryjin` executable and the zero-dependency
`ryjin.pydantic_ai` companion module. It declares zero extra plugin dependencies and uses `pytest`
installed in your project environment (or install both together with `pip install "ryjin[pytest]"` /
`uvx --with pytest ryjin`). Prebuilt wheels are published on PyPI for the platforms below, so
`uvx ryjin` and `pip install ryjin` require no Rust toolchain.

## With uv, pipx, or pip

=== "uv"

    ```console
    $ uv tool install ryjin
    $ uvx ryjin                 # or run it without installing
    ```

=== "pipx"

    ```console
    $ pipx install ryjin
    ```

=== "pip"

    ```console
    $ pip install ryjin
    ```

As a development dependency of a project:

```console
$ uv add --dev ryjin
```

For the optional Pydantic AI V2 capability (`ryjin.pydantic_ai.RyjinCapability`), install
`pydantic-ai` separately in the same environment:

```console
$ uv add --dev ryjin pydantic-ai
```

Wheels are published for these platforms:

| OS | Architectures |
| -- | ------------- |
| Linux | x86-64, AArch64, x86-64 musl |
| macOS | Apple silicon, Intel |
| Windows | x86-64 |

## In pre-commit

Add the hook from [`koxudaxi/ryjin-pre-commit`](https://github.com/koxudaxi/ryjin-pre-commit)
to `.pre-commit-config.yaml`. It installs the prebuilt wheel from PyPI (no Rust toolchain needed),
passes staged Python files to `ryjin --affected`, and automatically prefers your project's
`./.venv` over pre-commit's isolated hook environment:

```yaml
repos:
  - repo: https://github.com/koxudaxi/ryjin-pre-commit
    rev: v0.5.11
    hooks:
      - id: ryjin
```

## In GitHub Actions

Use the composite GitHub Action (`./action.yml`) to install the prebuilt wheel for the runner
platform, cache `.ryjin_cache`, and optionally run your test suite:

```yaml
- uses: koxudaxi/ryjin@v0.5.11
  with:
    args: --cold -n auto --cov
```

Omit `args` to only install `ryjin` onto `PATH`.

## Check the installation

```console
$ ryjin --version
$ ryjin --help
```

## Supported Python versions

- ryjin executes `pytest` and `unittest` suites on CPython 3.11 through 3.15.
- On Python 3.14 and newer, ryjin auto-selects fork-free `PEP 734` sub-interpreters
  (`concurrent.interpreters`) across Linux, macOS, and Windows.
- On Python 3.11 through 3.13, ryjin uses copy-on-write `fork` on POSIX or isolated parallel
  `spawn` subprocess workers (`--backend spawn`) on Windows and multi-threaded parent processes.
- `ryjin attach` uses `PEP 768` (`sys.remote_exec`), which requires Python 3.14 or newer.
- ryjin resolves `.venv/bin/python` without dereferencing symlinks so CPython preserves
  `pyvenv.cfg` and virtual environment `site-packages`. Pass `--python /path/to/python` to target
  a specific interpreter explicitly.

## From source

??? note "Only for a platform without a wheel, or for development on ryjin"

    ryjin requires Rust 1.99 or newer:

    ```console
    $ git clone https://github.com/koxudaxi/ryjin
    $ cd ryjin
    $ cargo build --release --locked --bin ryjin
    ```

    Installing from the source distribution builds the same binary and bundles the companion
    `python/ryjin/` package with `maturin`.
