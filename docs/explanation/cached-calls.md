# Cached calls

You edit one file of a large project, and the evaluation plans all of it
again. The tracing cache doesn't help, because it keeps one entry for the
whole command ([How caching works](caching.md)). `builtins.cache` and
`builtins.address` let you mark points inside the evaluation, so that an
edit runs only the parts that could see it.

```nix
let
  pkgs = builtins.address { src = nixpkgs; system = "x86_64-linux"; } (
    { src, system }: import src { inherit system; }
  );
in
builtins.cache { inherit pkgs; src = ./foo; } (
  { pkgs, src }: pkgs.stdenv.mkDerivation { name = "foo"; inherit src; }
)
```

Both take a set of inputs and a function of that set. The function sees its
inputs and nothing else, so the inputs and the code decide the result. The
hash of the two is the identity of the call. It works like a derivation, with
the evaluator as the builder.

## The two builtins

`cache` is for a result you could write to a file: a list, a parsed lock
file, a derivation. `address` is for a value you call or select from, such
as a package set.

| | `cache` | `address` |
|---|---|---|
| result | plain data and derivations | any value |
| evaluated | completely, before the call returns | lazily, like any other value |
| kept | on disk, for later runs | in memory, for this run |
| as an input, identified by | its content | the hash of its call |

A value from `address` is evaluated when something needs it, and only as far as
that thing needs. A call that takes `pkgs` evaluates its outermost set, to see
what it is, and no package in it. When every such call is found on disk,
nothing more is evaluated. When one isn't, that call evaluates what it uses of
`pkgs`, and the other calls of the run share that work. Nothing of `pkgs`
itself is kept for the next run.

There are two builtins because evaluation is lazy. To learn whether a value is
plain data, the evaluator has to evaluate all of it, and for a package set
that would be all of nixpkgs. So you say which one you mean.

## Inputs

Each input is hashed by what it is:

| input | hashed by |
|---|---|
| a string, number, Boolean or `null` | its value, and the context of a string |
| a list or a set | its elements |
| a path | the content of the file or directory |
| a derivation | its `.drv` path and its outputs |
| the result of `address` | the hash of that call |

A function has no content to hash, so it's an error as an input. Write it
inside the function of the call, where it counts as code, or return it from
`address`. A flake holds functions, so pass its `outPath`.

The result of `cache` is plain data, so it's an input like any other. That
stops a change from spreading. If one call runs again and returns the same
list, the calls that take the list are found on disk.

A tree in a git repository is read once. The cache keeps its hash under the
id that git gives the tree. Git's index has the id of every file that git has
seen, so a run costs one `lstat` for each file, and reads only the files that
changed since or that git doesn't track. Another clone, another worktree and
another branch find the same hash when they have the same files.

Outside a repository, the hash is kept under what `lstat` says of every file:
the size, the times, the inode and the mode. So is the hash of a tree with
more than 16 MB that git doesn't track, and of every tree when the git config
has a filter other than that of Git LFS. Such a filter can leave a change out
of the id.

After an edit of one file, the whole input is read again. A few small inputs
are cheaper than one large one.

iets takes the hash before the call reads the files, and doesn't check again.
If you edit a file between the two, the call is stored with the new contents
under the old hash. Putting the old contents back then finds that wrong
result, until you run with an empty cache or change the input.

A path holds everything that's on disk, `.git` and build directories included.
To pass only the files that git tracks, use the tree of a flake or
`(builtins.fetchGit ./.).outPath`.

A derivation reaches the function as the set that `import` of its `.drv` file
gives: the name, the outputs and their paths. An output that you selected, such
as `openssl.dev`, stays selected. Attributes such as `override`, `version` and
`meta` aren't in it. A function that needs them takes the package set. The same
goes for a derivation in a result. A derivation whose `outPath` was replaced
is an error, because the `.drv` file doesn't have the new one.

## Closed functions

The function can use its argument, the builtins and what it defines itself. A
variable of the surrounding code is an error, because a change of it would
change the result and not the hash.

The hash covers the function in its compiled form, with positions relative to
its start. An edit elsewhere in the file changes nothing, and neither does a
comment. For the same reason `__curPos` and `builtins.unsafeGetAttrPos` give
`null` for code of the function itself, because its line can move while the
hash stays.

## Sealed reads

A path input becomes a store path, the one that `"${./foo}"` gives. The
function reads its files there, as a flake reads its own tree. The name of
every file it can read then fixes the bytes of that file.

Code that runs inside a call is sealed. It reads the store paths of its inputs
and what a fetch with a hash returns. A read of anything else is an error. That
includes `pathExists` of a store path that no input names: the answer `false`
could be stored and later be wrong.

Sealed code gets the builtins of pure evaluation, whatever the mode of the
command. `currentTime` and `builtins.storePath` fail, `getEnv` gives an empty
string, and `<nixpkgs>` finds nothing. Pass the system as an input, because
files that a call imports have no `currentSystem`.

A sealed value depends on content alone, whichever call made it. So calls
share the files they import: ten calls that take `./lib` evaluate it once.

Whether code is sealed follows from where it came from, not from who runs it.
A thunk of `pkgs` can be forced by any call, or by a helper thread, and it's
sealed there too. A path carries the same mark. When your own code gives
`./foo.nix` to `pkgs.callPackage`, the path is yours, and the function in
nixpkgs can import it.

## Stored results

An entry holds the value. For a derivation, that's its path, its outputs and
the hash that other derivations need to refer to it. The `.drv` file itself
isn't in the entry. When a build needs one that the store doesn't have either,
the call runs again and makes it. The same goes for a source.

A call that fails is never stored. A call that prints, with `trace`, `warn` or
a lint, isn't either, so its message comes back in every run. Neither is a call
that runs while another thread prints, so a few calls can run once more.

Nothing in the key or in an entry says which machine or which folder it came
from. Besides the inputs and the function, the key holds the build of iets and
the store directory. So two checkouts share their entries, and the directory
`calls` can be copied to another machine. Lint settings aren't in the key: a
lint that you turn on shows up in the calls that run, and `--no-call-cache`
runs all of them.

A path input keeps the name of its file or directory, which is a part of its
store path. `./src` is the same everywhere. `./.` has the name of the folder
that the checkout is in, except in a flake, where it's always `source`. Outside
a flake, use `builtins.path { path = ./.; name = "source"; }`.

The entries are in `~/.cache/iets/calls`. A run writes its results to one file,
a pack with a sorted index at its end, as the input store does. A later run
reads the indexes when it starts, and then finds a result with a binary search
and one read. When there are four packs of similar size, the run that wrote
the last one merges them. A pack is removed after 30 days.

`--timings` says how many calls were found and how many ran.
`--no-call-cache` runs all of them. `--dump-drvs` does too, because it writes
the `.drv` files.

## What decides the benefit

A call is found again when nothing it takes has changed, so narrow inputs
matter more than anything else. A call that takes a whole directory runs again
when any file in it changes, even one it never reads. A wrong boundary costs
time. It can't give a wrong result.

Calls nest. When an outer call runs again, the inner ones can still be found,
and only the work between them is repeated.

Some evaluations don't split. Each option of a NixOS system can depend on
every module, so a system is one call, and an edit of any module runs all of
it.

A call costs a few microseconds to hash, store or find, so a function that
does less than that isn't worth one. A path that is in the store already costs
nothing, because its name is its hash.

## Independent pieces and a link step

Most parts of a build only point at each other. A compile command names the
directory of a library, and nothing about the command depends on what's in
there. If the call gets the real path, it runs again each time the library
changes. So let calls return plans with names in them, and fill in the names
at the end:

```nix
let
  plan = builtins.cache { src = ./foo; } (
    { src }:
    {
      name = "foo";
      script = [ "cc ${src}/main.c -L" { dep = "openssl"; } "/lib -o $out" ];
    }
  );
  link = part: if part ? dep then "${pkgs.${part.dep}}" else part;
in
derivation {
  inherit (plan) name;
  system = "x86_64-linux";
  builder = "/bin/sh";
  args = [ "-c" (builtins.concatStringsSep "" (map link plan.script)) ];
}
```

With another openssl, the derivation changes and the plan is found. The call
can't depend on the path by accident, because it never had it.

What a piece needs of another decides what to pass:

| it needs | pass |
|---|---|
| to point at it | a name, for the link step |
| a fact about it, such as which headers a header includes | the result of a call that returns only that |
| what's in it | the path |

The link step runs over a whole plan when anything in it changes. Keep it to
filling in names and making derivations, and leave decisions to the calls. It
can be a call too, one for each target, so an edit links only the targets that
it reaches.

## Why the inputs are declared

The evaluator could find the inputs by itself instead. It could label each
value with the files it came from, or record what each thunk reads. Both work
on code that nobody prepared, which is what an evaluation of nixpkgs needs.
Both also cost something for every value, and a result is then found or lost as
a whole job: one changed file evaluates the job from the start.

Declared inputs cost something at the call and nothing elsewhere. In exchange,
you write the boundaries yourself.

## Other evaluators

Nix has neither builtin. A call is an ordinary application with a cache
around it, so a file can define them where they're missing:

```nix
cache = builtins.cache or (inputs: f: f inputs);
address = builtins.address or (inputs: f: f inputs);
```

The values are the same, apart from what this page says about paths,
derivations and positions.
