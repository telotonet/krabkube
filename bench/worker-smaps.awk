function emit() {
  if (perms == "") return
  row = sprintf("%s\t%s\t%d\t%d\t%d\t%d\t%s", perms, offset, size, rss, anon, rss - anon, path)
  if (path ~ /^\//) print row
  else nonfile_rows[++count] = row
  if (path == "/usr/local/bin/krab") executable = 1
}

BEGIN {
  header = "perms\toffset_hex\tsize_kib\trss_kib\tanonymous_kib\tnonanonymous_kib\tpath"
  print header
}

/^[[:xdigit:]]+-[[:xdigit:]]+[[:space:]]/ {
  emit()
  if ($6 ~ /^\//) path = substr($0, index($0, "/"))
  else if ($6 ~ /^\[/) path = substr($0, index($0, "["))
  else path = "[anonymous]"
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
  print "\nsmaps mappings without a file path"
  print header
  for (i = 1; i <= count; i++) print nonfile_rows[i]
}
