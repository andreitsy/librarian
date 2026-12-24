#!/bin/sh
# Stands in for a converter that never finishes. Like ddjvu, it also puts a temporary file next to
# its output.
echo partial >"$2"
echo temporary >"$2.4rT9xq"
exec sleep 60
