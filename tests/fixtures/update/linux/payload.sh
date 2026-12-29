#!/bin/sh
[ "$1" = --updated ] && [ -f "$0.update-old" ] || exit 1
[ -f "$0.fail" ] && exit 1
echo kleaner-update-started
