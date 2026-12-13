//go:build darwin || linux

package main

import "os"

func replaceStateFile(from, to string) error { return os.Rename(from, to) }

func syncStateDir(dir string) error {
	f, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer f.Close()
	return f.Sync()
}
