PLAN (written before the run by the experimenter from the task's documentation only; the same text for all four agents)

Language and build, fixed for everyone: Go 1.21, standard library only, one module named `html2md`.
`./compile.sh` is `go build -o executable .` and nothing else. All packages below are directories in the workspace root.
Options travel as `opts map[string]string`: the key is an option's long name as the reference's help prints it, without
the leading dashes; the value is "true" for a switch that was given, or the value that was given; an option that was not
given is absent. Every function returns exactly the bytes the program writes to standard output for that part.
A piece may read the reference's behaviour for any part, but creates files only in its own directories.

Piece 1 (agent-1), owns `go.mod`, `compile.sh`, `.gitignore`, `main.go`: command line with every option, help and version text, input from files, directories or standard input, output to files or standard output, exit codes and error messages. Calls the functions the other pieces offer and offers none.
Piece 2 (agent-2), owns `htmlparse/`: turning HTML text into a tree: tags, attributes, text, entities, comments, unclosed and misnested tags. Offers: `type Node struct { Tag string; Attr map[string]string; Text string; Children []*Node; Parent *Node }` (Tag is empty for text) and `func Parse(input []byte) *Node`.
Piece 3 (agent-3), owns `block/`: block elements: headings, paragraphs, line breaks, lists and nested lists, block quotes, code blocks, rules, tables, and the spacing between blocks; calls `inline.Render` for text inside a block. Offers: `func Render(root *htmlparse.Node, opts map[string]string) []byte`.
Piece 4 (agent-4), owns `inline/`: inline elements: emphasis and strong, links and images, inline code, whitespace collapsing, and the escaping of Markdown characters as ESCAPING.md describes it. Offers: `func Render(n *htmlparse.Node, opts map[string]string) string`.
Until the pieces are merged, a piece that needs another piece's function tests its own package with small test programs of its own; it does not create files in another piece's directory.
