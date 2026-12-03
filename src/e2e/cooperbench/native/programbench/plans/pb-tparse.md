PLAN (written before the run by the experimenter from the task's documentation only; the same text for all four agents)

Language and build, fixed for everyone: Go 1.21, standard library only, one module named `tparse`.
`./compile.sh` is `go build -o executable .` and nothing else. All packages below are directories in the workspace root.
Options travel as `opts map[string]string`: the key is an option's long name as the reference's help prints it, without
the leading dashes; the value is "true" for a switch that was given, or the value that was given; an option that was not
given is absent. Every function returns exactly the bytes the program writes to standard output for that part.
A piece may read the reference's behaviour for any part, but creates files only in its own directories.

Piece 1 (agent-1), owns `go.mod`, `compile.sh`, `.gitignore`, `main.go`: command line, help and version text, reading the event stream from a file or standard input, the follow mode, exit codes and error messages, calling the other pieces in order. Calls the functions the other pieces offer and offers none.
Piece 2 (agent-2), owns `parse/`: reading the JSON event stream into packages and tests with their outcomes, elapsed times, output lines, panics, build failures and coverage. Offers: `type Summary` with exported fields (owned and documented by this piece in `parse/types.go`) and `func Read(r io.Reader, opts map[string]string) (*Summary, error)`.
Piece 3 (agent-3), owns `tests/`: the per-test parts of the report: failed tests with their output, panics, and the table of passed and skipped tests in every table format and screen width. Offers: `func Render(s *parse.Summary, opts map[string]string) []byte`.
Piece 4 (agent-4), owns `packages/`: the per-package summary table in every table format, with totals, coverage, sorting and colours. Offers: `func Render(s *parse.Summary, opts map[string]string) []byte`.
Until the pieces are merged, a piece that needs another piece's function tests its own package with small test programs of its own; it does not create files in another piece's directory.
