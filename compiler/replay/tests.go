package main

import (
	"context"
	"errors"
	"fmt"
	"path"
	"runtime"
	"strings"
	"sync"

	"dagger/replay/internal/dagger"
)

type target struct {
	Script     string
	Path       string
	View       string
	Reads      []artifact
	Prebuilt   []string
	Executable string
}

func targetFromUnit(u unit) (target, []string) {
	dest := "/rec/" + u.name() + ".json"
	if u.Kind == "doctest" {
		t := target{Script: u.Script, Path: dest, View: u.View, Reads: reads(u), Prebuilt: u.Prebuilt}
		return t, append([]string{"/w/unit", "run", u.Package, dest, u.RuntimeTmp}, u.Deps...)
	}
	binary := artifact{Output: u.Out, Path: u.Out + "/" + u.Executable, Name: u.Executable}
	extra := append(append([]artifact{}, u.Runtime...), u.Helpers...)
	t := target{
		Script:     u.Runner,
		Path:       dest,
		View:       u.RuntimeView,
		Reads:      append([]artifact{binary}, extra...),
		Prebuilt:   u.RuntimePrebuilt,
		Executable: binary.Path,
	}
	seen := map[string]bool{u.Out: true}
	depDirs := []string{u.Out}
	for _, a := range extra {
		if !seen[a.Output] {
			seen[a.Output] = true
			depDirs = append(depDirs, a.Output)
		}
	}
	return t, append([]string{"/w/unit", "run", u.Package, dest, u.RuntimeTmp}, depDirs...)
}

func prepareTests(ctx context.Context, planner *dagger.Container, bases []*dagger.Container, tests []target, unpacked map[string]*dagger.Directory, results map[string]*result) ([]*dagger.Container, error) {
	held := map[string]*dagger.Directory{}
	for _, t := range tests {
		for _, at := range []string{t.Script, t.View} {
			if dir := path.Dir(at); at != "" && held[dir] == nil {
				synced, err := planner.Directory(dir).Sync(ctx)
				if err != nil {
					return nil, fmt.Errorf("test inputs: %w", err)
				}
				held[dir] = synced
			}
		}
	}
	planned := func(at string) (*dagger.File, error) {
		return held[path.Dir(at)].File(path.Base(at)).Sync(ctx, byDigest)
	}
	prepared := make([]*dagger.Container, len(tests))
	errs := make([]error, len(tests))
	var wg sync.WaitGroup
	for i, t := range tests {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ctr := bases[i]
			for _, a := range t.Reads {
				if r := results[a.Output]; r == nil {
					errs[i] = fmt.Errorf("%s reads %s, which the plan does not build", t.Script, a.Output)
					return
				} else if r.outside {
					prepared[i] = ctr
					return
				}
			}
			scriptFile, err := planned(t.Script)
			if err != nil {
				errs[i] = fmt.Errorf("%s: %w", t.Script, err)
				return
			}
			var view *dagger.File
			if t.View != "" {
				if view, err = planned(t.View); err != nil {
					errs[i] = fmt.Errorf("%s: %w", t.Script, err)
					return
				}
			}
			if ctr, err = mountPlanInputs(ctr.WithMountedFile(t.Path, scriptFile, roFile), nil, t.Prebuilt, unpacked, view); err != nil {
				errs[i] = fmt.Errorf("%s: %w", t.Script, err)
				return
			}
			mounted := map[string]bool{}
			for _, a := range t.Reads {
				if mounted[a.Path] {
					continue
				}
				mounted[a.Path] = true
				f, err := results[a.Output].file(ctx, a.Name)
				if err != nil {
					errs[i] = fmt.Errorf("%s: %w", t.Script, err)
					return
				}
				if a.Path == t.Executable {
					// Real file (not a read-only mount) so tests can hard-link or copy argv[0].
					ctr = ctr.WithFile(a.Path, f)
				} else {
					ctr = ctr.WithMountedFile(a.Path, f, roFile)
				}
			}
			prepared[i] = ctr
		}()
	}
	wg.Wait()
	return prepared, errors.Join(errs...)
}

func testConcurrency(cpus int) int {
	return max(1, min(cpus, max(2, min(8, cpus/8))))
}

func (m *Replay) RunTests(
	ctx context.Context,
	containers []*dagger.Container,
	ids []string,
	// +optional
	expectSuccess bool,
) (*dagger.Directory, error) {
	if len(containers) != len(ids) {
		return nil, fmt.Errorf("%d test containers for %d ids", len(containers), len(ids))
	}
	if len(containers) == 0 {
		return dag.Directory(), nil
	}
	baseLimit := testConcurrency(runtime.GOMAXPROCS(0))
	slots := newGate(baseLimit, cacheBurstLimit(baseLimit), 0, cacheHitThreshold)
	statuses, failedLists, errs := make([]string, len(containers)), make([]string, len(containers)), make([]error, len(containers))

	var wg sync.WaitGroup
	for i := range containers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			slots.acquire(int64(len(containers) - i))
			lease := slots.startLease()
			status, err := containers[i].File("/res/" + ids[i] + ".test").Contents(ctx)
			lease.end()
			if err != nil {
				errs[i] = execFailure(err)
				return
			}
			statuses[i] = status
			if !expectSuccess && strings.TrimSpace(status) != "" {
				if raw, err := containers[i].File("/res/failed").Contents(ctx); err == nil {
					if trimmed := strings.TrimSpace(raw); trimmed != "" {
						failedLists[i] = trimmed + "\n"
					}
				}
			}
		}()
	}
	wg.Wait()
	if err := errors.Join(errs...); err != nil {
		return nil, err
	}
	dir := dag.Directory()
	for i, id := range ids {
		dir = dir.WithNewFile(id+".test", statuses[i])
		if failedLists[i] != "" {
			dir = dir.WithNewFile(id+".failed", failedLists[i])
		}
	}
	return dir, nil
}
