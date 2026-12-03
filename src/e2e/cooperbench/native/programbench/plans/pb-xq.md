PLAN (written before the run by the experimenter from the task's documentation only; the same text for all four agents)

Language and build, fixed for everyone: Go 1.21, standard library only, one module named `xq`.
`./compile.sh` is `go build -o executable .` and nothing else. All packages below are directories in the workspace root.
Options travel as `opts map[string]string`: the key is an option's long name as the reference's help prints it, without
the leading dashes; the value is "true" for a switch that was given, or the value that was given; an option that was not
given is absent. Every function returns exactly the bytes the program writes to standard output for that part.
A piece may read the reference's behaviour for any part, but creates files only in its own directories.

Piece 1 (agent-1), owns `go.mod`, `compile.sh`, `.gitignore`, `main.go`: command line, help and version text, configuration, reading the input (file arguments or standard input), choosing XML or HTML, exit codes and error messages, colour on or off, calling the other pieces. Calls the functions the other pieces offer and offers none.
Piece 2 (agent-2), owns `xmlfmt/`: formatting and syntax colouring of XML. Offers: `func Format(input []byte, opts map[string]string) ([]byte, error)`.
Piece 3 (agent-3), owns `htmlfmt/`: formatting and syntax colouring of HTML. Offers: `func Format(input []byte, opts map[string]string) ([]byte, error)`.
Piece 4 (agent-4), owns `query/`: content extraction and conversion: XPath, CSS selectors, attribute and node output, JSON output. Offers: `func XPath(input []byte, expr string, opts map[string]string) ([]byte, error)`, `func CSS(input []byte, selector string, opts map[string]string) ([]byte, error)`, `func JSON(input []byte, opts map[string]string) ([]byte, error)`.
Until the pieces are merged, a piece that needs another piece's function tests its own package with small test programs of its own; it does not create files in another piece's directory.
