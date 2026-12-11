import sys

path, extra = sys.argv[1], sys.argv[2]
s = open(path, encoding="utf-8").read()
old_doc = "//! same way. Backup and restore are covered with the snapshot feature."
assert s.count(old_doc) == 1
s = s.replace(
    old_doc,
    "//! same way. Rules, notes, saved filters and evidence also survive a live\n"
    "//! backup, a restore to a fresh path and reopen.",
)
old_use = "    ScopeLabel, WorkbenchCore,\n};"
assert s.count(old_use) == 1
s = s.replace(old_use, "    ScopeLabel, WorkbenchCore, restore_backup,\n};")
s = s.rstrip("\n") + "\n" + open(extra, encoding="utf-8").read()
open(path, "w", encoding="utf-8", newline="\n").write(s)
print("appended")
