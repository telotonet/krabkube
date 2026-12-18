function emit() {
  if (path == "") return
  printf "%s\t%s\t%d\t%d\t%d\t%d\t%s\n", perms, offset, size, rss, anon, rss - anon, path
  if (path == "/usr/local/bin/krab") executable = 1
}

BEGIN {
  print "perms\toffset_hex\tsize_kib\trss_kib\tanonymous_kib\tnonanonymous_kib\tpath"
}

/^[[:xdigit:]]+-[[:xdigit:]]+[[:space:]]/ {
  emit()
  path = ($6 ~ /^\//) ? substr($0, index($0, "/")) : ""
  perms = $2
  offset = $3
  size = rss = anon = 0
}

$1 == "Size:" { size = $2 }
$1 == "Rss:" { rss = $2 }
$1 == "Anonymous:" { anon = $2 }

END {
  emit()
  if (!executable) exit 1
}
