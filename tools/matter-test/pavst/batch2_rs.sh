#!/bin/bash
# batch2_rs.sh <binary> <tests...>: like batch_rs.sh for a list of tests; TC_UMFULA_* run from /w.
bin=$1; shift
out=/tmp/snapwork/batch2-rs.txt
: > $out
for t in "$@"; do
	case $t in TC_TLS*) ep=0;; *) ep=1;; esac
	extra=""
	case $t in TC_UMFULA_*) extra="-e TEST_PATH=/w/$t.py -e PYTHONPATH=/chip/src/python_testing";; esac
	docker run --rm --network pavst-net -e TEST=$t -e "TEST_ARGS=--endpoint $ep" $extra -v $HOME/matter/chip:/chip -v /tmp/snapwork:/w ghcr.io/project-chip/chip-build:222 bash /w/tc_run_rs.sh /w/bins/$bin $t >/dev/null 2>&1
	if grep -q "\[Test\] test_$t PASS" /tmp/snapwork/pavst-$t/test.log; then r=PASS; else r=FAIL; fi
	f=$(grep -E "Details=|TypeError|AssertionError" /tmp/snapwork/pavst-$t/test.log | head -1 | cut -c1-200)
	echo "$t | $r | $f" >> $out
done
echo DONE >> $out
