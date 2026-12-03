PLAN (written before the run by the experimenter from the task's documentation only; the same text for all four agents)

Language and build, fixed for everyone: Go 1.21, standard library only, one module named `ag`.
`./compile.sh` is `go build -o executable .` and nothing else. All packages below are directories in the workspace root.
Options travel as `opts map[string]string`: the key is an option's long name as the reference's help prints it, without
the leading dashes; the value is "true" for a switch that was given, or the value that was given; an option that was not
given is absent. Every function returns exactly the bytes the program writes to standard output for that part.
A piece may read the reference's behaviour for any part, but creates files only in its own directories.

Piece 1 (agent-1), owns `go.mod`, `compile.sh`, `.gitignore`, `main.go`: command line with every option and its negation, help and version text, the file type list, statistics, exit codes, reading standard input, calling the other pieces for each file. Calls the functions the other pieces offer and offers none.
Piece 2 (agent-2), owns `walk/`: which files are searched: recursion and depth, hidden files, symbolic links, ignore files and ignore options, file type and file name filters, binary detection. Offers: `func Files(paths []string, opts map[string]string, visit func(path string, data []byte))`.
Piece 3 (agent-3), owns `match/`: the pattern: literal or regular expression, case rules, whole words, inverted matches, multi-line matches, match limits. Offers: `type Matcher interface { Find(data []byte) [][2]int }` (byte offsets of each match) and `func Compile(pattern string, opts map[string]string) (Matcher, error)`.
Piece 4 (agent-4), owns `output/`: printing: file headings and grouping, line numbers and columns, context lines, colours, the count, files-only, only-matching, vimgrep, ackmate and null-separated forms. Offers: `func File(w io.Writer, path string, data []byte, matches [][2]int, opts map[string]string)` and `func End(w io.Writer, opts map[string]string)`.
Until the pieces are merged, a piece that needs another piece's function tests its own package with small test programs of its own; it does not create files in another piece's directory.
