#!/bin/bash

check() {
    command -v "$1" >/dev/null 2>&1
}

if ! check git; then
    echo "Error: git is not installed."
    exit 1
fi

if [[ "$1" == "delete" || "$1" == "d" ]]; then
    tag="v$2"

    git tag -d "$tag"
    git push origin --delete "$tag"
else
    tag="v$1"

    git tag "$tag"
    git push origin "$tag"
fi
