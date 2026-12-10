package main

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

// Serialize updates to the same installed GUI without requiring write access
// to its installation directory.
func acquireInstallationLease(root string) (*os.File, error) {
	cache, err := os.UserCacheDir()
	if err != nil {
		return nil, err
	}
	if err = os.MkdirAll(cache, 0700); err != nil {
		return nil, err
	}
	cache, err = filepath.EvalSymlinks(cache)
	if err != nil {
		return nil, err
	}
	directory := filepath.Join(cache, "passession-update-locks")
	if err = mkdirPrivate(directory); err != nil && !errors.Is(err, os.ErrExist) {
		return nil, err
	}
	if err = privatePath(directory, true); err != nil {
		// Helpers through 0.13.61 left this directory to the cache's inherited
		// DACL, which can grant another principal read access and fail every update.
		if err = restrictDirectory(directory); err != nil {
			return nil, err
		}
		if err = privatePath(directory, true); err != nil {
			return nil, err
		}
	}
	if runtime.GOOS == "windows" {
		root = strings.ToLower(normalizedWindowsPath(root))
	}
	key := sha256.Sum256([]byte(root))
	return acquireLease(filepath.Join(directory, hex.EncodeToString(key[:])+".lock"))
}
