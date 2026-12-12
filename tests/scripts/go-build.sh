#!/bin/sh
set -e
mkdir /tmp/h
cd /tmp/h
printf 'package main\nimport "fmt"\nfunc main() { fmt.Println("built and ran") }\n' > m.go
go mod init h 2>/dev/null
go build
./h
