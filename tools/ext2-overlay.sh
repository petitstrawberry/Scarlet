# Writes the files under DIR into the ext2 image IMAGE at the same paths.
#
# Usage: ext2-overlay IMAGE DIR
#
# Directories, regular files and symbolic links are written owned by root
# with their permission bits; a file already at a path is replaced, and a
# directory already there keeps its owner and mode. macOS Finder metadata
# (.DS_Store) is left out. Needs debugfs (e2fsprogs) and GNU coreutils.

if [ $# -ne 2 ]; then
  echo "Usage: ext2-overlay IMAGE DIR" >&2
  exit 2
fi
image="$1"
dir="$2"
if [ ! -d "$dir" ]; then
  echo "error: $dir is not a directory" >&2
  exit 1
fi
dir="$(cd "$dir" && pwd)"

export DEBUGFS_PAGER=__none__
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# A debugfs argument: double-quoted, with each quote doubled.
quote() {
  printf '"%s"' "${1//\"/\"\"}"
}

# The entries under DIR, parents first, as paths in the image.
paths=()
while IFS= read -r -d '' path; do
  case "$path" in
    *$'\n'*)
      echo "error: cannot write a name with a newline: $path" >&2
      exit 1
      ;;
  esac
  case "$(basename "$path")" in
    .DS_Store) continue ;;
  esac
  paths+=("${path#"$dir"}")
done < <(find "$dir" -mindepth 1 -print0)
if [ ${#paths[@]} -eq 0 ]; then
  exit 0
fi

# What each path is in the image now: missing, directory, or other. debugfs
# echoes each command before its output, so the blocks come in order.
for path in "${paths[@]}"; do
  echo "stat $(quote "$path")"
done > "$work/stat"
debugfs -f "$work/stat" "$image" 2>&1 | awk '
  /^debugfs: / { if (n) print kind; n++; kind = "other"; next }
  /File not found by ext2_lookup/ { kind = "missing" }
  /Type: directory/ { kind = "directory" }
  END { if (n) print kind }
' > "$work/kinds"
mapfile -t kinds < "$work/kinds"
if [ ${#kinds[@]} -ne ${#paths[@]} ]; then
  echo "error: could not read $image with debugfs" >&2
  exit 1
fi

for index in "${!paths[@]}"; do
  path="${paths[$index]}"
  kind="${kinds[$index]}"
  host="$dir$path"
  target="$(quote "$path")"
  if [ -d "$host" ] && [ ! -L "$host" ]; then
    case "$kind" in
      directory) continue ;;
      missing) echo "mkdir $target" ;;
      *)
        echo "error: $path is a directory in $dir but not in $image" >&2
        exit 1
        ;;
    esac
    mode=04
  else
    case "$kind" in
      directory)
        echo "error: $path is a directory in $image but not in $dir" >&2
        exit 1
        ;;
      other) echo "rm $target" ;;
    esac
    if [ -L "$host" ]; then
      echo "symlink $target $(quote "$(readlink "$host")")"
      mode=012
    elif [ -f "$host" ]; then
      echo "write $(quote "$host") $target"
      mode=010
    else
      echo "error: $host is not a directory, file or symbolic link" >&2
      exit 1
    fi
  fi
  echo "sif $target uid 0"
  echo "sif $target gid 0"
  if [ ! -L "$host" ]; then
    echo "sif $target mode $mode$(stat -c %04a "$host")"
  fi
done > "$work/write"

# debugfs reports failures on its output and still exits 0: any line that is
# not an echoed command or an allocated inode is one.
debugfs -w -f "$work/write" "$image" > "$work/log" 2>&1
if grep -v -e '^debugfs ' -e '^debugfs: ' -e '^Allocated inode: ' -e '^$' "$work/log" >&2; then
  echo "error: could not write $dir into $image" >&2
  exit 1
fi
