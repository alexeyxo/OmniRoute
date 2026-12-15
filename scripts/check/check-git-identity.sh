#!/usr/bin/env sh
# Optional guard against mismatched commit identities on a shared checkout.
# Set omniroute.expectedEmail and optionally omniroute.expectedName in Git
# configuration. Use repeated omniroute.legacyEmail values for retired addresses.
# A contributor can still receive author credit through --author.
expected_name=$(git config --get omniroute.expectedName 2>/dev/null)
expected_email=$(git config --get omniroute.expectedEmail 2>/dev/null)
legacy_emails=$(git config --get-all omniroute.legacyEmail 2>/dev/null)

[ -z "$expected_email" ] && exit 0

an=$(git var GIT_AUTHOR_IDENT    2>/dev/null | sed 's/ <.*//')
ae=$(git var GIT_AUTHOR_IDENT    2>/dev/null | sed 's/.*<//; s/>.*//')
cn=$(git var GIT_COMMITTER_IDENT 2>/dev/null | sed 's/ <.*//')
ce=$(git var GIT_COMMITTER_IDENT 2>/dev/null | sed 's/.*<//; s/>.*//')

fail=0

if [ "$ce" != "$expected_email" ] || { [ -n "$expected_name" ] && [ "$cn" != "$expected_name" ]; }; then
  echo "🛑 Unexpected committer for this machine: $cn <$ce>" >&2
  fail=1
fi

if [ -n "$expected_name" ] && [ "$ae" = "$expected_email" ] && [ "$an" != "$expected_name" ]; then
  echo "🛑 Author uses the maintainer email under a different name: $an <$ae>" >&2
  fail=1
fi

for legacy in $legacy_emails; do
  if [ "$ae" = "$legacy" ]; then
    echo "🛑 Author uses a retired email address: $an <$ae>" >&2
    fail=1
  fi
  if [ "$ce" = "$legacy" ]; then
    echo "🛑 Committer uses a retired email address: $cn <$ce>" >&2
    fail=1
  fi
done

[ "$fail" = "0" ] && exit 0

cat >&2 <<MSG

   Expected identity on this machine: $expected_name <$expected_email>
   Update your Git configuration with the following commands.
     git config --global user.name  "$expected_name"
     git config --global user.email "$expected_email"
   Use the contributor’s own email address when giving author credit.
     git commit --author="Contributor Name <contributor@example.org>"
MSG
exit 1
