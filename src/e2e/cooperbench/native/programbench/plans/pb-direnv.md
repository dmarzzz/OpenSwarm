PLAN (written before the run by the experimenter from the task's documentation only; the same text for all four agents)

Language and build, fixed for everyone: Go 1.21, standard library only, one module named `direnv`.
`./compile.sh` is `go build -o executable .` and nothing else. All packages below are directories in the workspace root.
Options travel as `opts map[string]string`: the key is an option's long name as the reference's help prints it, without
the leading dashes; the value is "true" for a switch that was given, or the value that was given; an option that was not
given is absent. Every function returns exactly the bytes the program writes to standard output for that part.
A piece may read the reference's behaviour for any part, but creates files only in its own directories.

Piece 1 (agent-1), owns `go.mod`, `compile.sh`, `.gitignore`, `main.go`, `config/`: command dispatch for every command, help and version, the configuration file, the allow, deny, permit, block, revoke and prune commands with their stored state, `status`, exit codes and messages. Offers: `config.Load(env map[string]string) (map[string]string, error)` for the other pieces.
Piece 2 (agent-2), owns `shells/`: everything specific to a shell: the `hook` command's text for each shell and the encoding of an environment change for each shell and for JSON and the other export formats. Offers: `func Hook(shell string, selfPath string) ([]byte, error)` and `func Export(shell string, set map[string]string, unset []string) ([]byte, error)`.
Piece 3 (agent-3), owns `envdiff/`: loading an `.envrc` or `.env` file through bash, comparing environments, the encoded diff and watch list the program keeps in the environment, and the `export`, `exec`, `reload`, `dump`, `apply_dump`, `show_dump`, `watch` and related commands built on them. Offers: `func Run(command string, args []string, env map[string]string, cfg map[string]string) (stdout []byte, stderr []byte, code int)`.
Piece 4 (agent-4), owns `stdlib/`: the `stdlib` command (the shell library the program prints), `fetchurl`, `dotenv` and the remaining small commands. Offers: `func Run(command string, args []string, env map[string]string, cfg map[string]string) (stdout []byte, stderr []byte, code int)`.
Until the pieces are merged, a piece that needs another piece's function tests its own package with small test programs of its own; it does not create files in another piece's directory.
