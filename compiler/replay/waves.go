package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"path"
	"strings"
	"sync"

	"dagger/replay/internal/dagger"
)

const maxWaves = 64

type scriptRun struct {
	printed string
	archive *dagger.File
	status  string
}

func (m *Replay) Waves(
	ctx context.Context,
	toolchain *dagger.Container,
	planner *dagger.Container,
	command []string,
	// +optional
	answers *dagger.Directory,
	// +optional
	archives *dagger.Directory,
) (*ReplayWaves, error) {
	if answers == nil || archives == nil {
		answers, archives = dag.Directory(), dag.Directory()
	}
	unpacked := map[string]*dagger.Directory{}
	built := map[string]*result{}
	var given []string
	pass := planner
	for range maxWaves {
		pass = pass.WithMountedDirectory("/answers", answers).WithExec(command, bare)
		body, err := pass.File("/rec/actions/wave.json").Contents(ctx)
		if err != nil {
			return nil, execFailure(err)
		}
		var p wavePlan
		if err := json.Unmarshal([]byte(body), &p); err != nil {
			return nil, fmt.Errorf("planning pass: %w", err)
		}
		if !p.Supported || len(p.Scripts)+len(p.Serve) == 0 {
			return &ReplayWaves{Pass: pass, Archives: archives, Answers: answers}, nil
		}
		if err := unpackAll(ctx, toolchain, archives, p.Crates, p.Prebuilt, unpacked); err != nil {
			return nil, err
		}
		var units []unit
		for _, u := range p.Units {
			if built[u.Out] == nil {
				units = append(units, u)
			}
		}
		planned := pass
		w := &walk{
			units:    units,
			base:     func(int) *dagger.Container { return toolchain },
			views:    func(dir string) *dagger.Directory { return planned.Directory(dir) },
			unpacked: unpacked,
			tolerate: true,
			built:    built,
		}
		for _, s := range p.Scripts {
			w.reads = append(w.reads, s.Program)
		}
		results, err := w.start(ctx)
		if err != nil {
			return nil, err
		}
		ran, err := runScripts(ctx, toolchain, pass, p.Scripts, unpacked, func(out string) (*result, error) {
			if r, ok := results[out]; ok {
				return finished(r, out)
			}
			return finished(built[out], out)
		})
		if err != nil {
			return nil, err
		}
		if err := failure(units, results); err != nil {
			return nil, err
		}
		for out, r := range results {
			built[out] = r
		}
		for i, s := range p.Scripts {
			if ran[i].archive == nil {
				answers = answers.WithNewFile(s.Key+".pass", ran[i].status)
				continue
			}
			answers = answers.WithNewFile(s.Key, ran[i].printed)
			archives = archives.WithFile(s.Key+".tar", ran[i].archive)
			unpacked[s.Out] = unpackOutput(toolchain, ran[i].archive, s.Out)
		}
		for _, g := range p.Serve {
			r, err := finished(built[g.Out], g.Out)
			if err != nil {
				return nil, err
			}
			pass = pass.WithMountedDirectory("/built/"+g.Name, r.dir, roDir)
			given = append(given, g.Name+" "+g.Recorded+"\n")
		}
		if len(p.Serve) > 0 {
			// One file avoids stacking a BuildKit layer per served unit.
			pass = pass.WithNewFile("/built/sums", strings.Join(given, ""))
		}
	}
	return nil, errors.New("planning did not settle: a pass kept asking for build scripts")
}

func finished(r *result, out string) (*result, error) {
	if r == nil {
		return nil, fmt.Errorf("the plan does not build %s", out)
	}
	<-r.done
	if r.linkDone != nil {
		<-r.linkDone
	}
	if r.err != nil {
		return nil, r.err
	}
	if r.linkErr != nil {
		return nil, r.linkErr
	}
	if r.outside {
		return nil, fmt.Errorf("%s: a third-party unit read the workspace", out)
	}
	return r, nil
}

func runScripts(ctx context.Context, toolchain, pass *dagger.Container, scripts []script, unpacked map[string]*dagger.Directory, built func(string) (*result, error)) ([]scriptRun, error) {
	ran := make([]scriptRun, len(scripts))
	errs := make([]error, len(scripts))
	var wg sync.WaitGroup
	for i, s := range scripts {
		wg.Add(1)
		go func() {
			defer wg.Done()
			fail := func(err error) { errs[i] = fmt.Errorf("build script %s: %w", s.Name, err) }
			var view *dagger.File
			if s.View != "" {
				var err error
				if view, err = pass.Directory(path.Dir(s.View)).File(path.Base(s.View)).Sync(ctx, byDigest); err != nil {
					fail(err)
					return
				}
			}
			ctr, err := mountPlanInputs(toolchain.WithNewFile("/rec/"+s.Name+".json", s.Command), s.Sources, s.Prebuilt, unpacked, view)
			if err != nil {
				fail(err)
				return
			}
			compiled, err := built(s.Program.Output)
			if err != nil {
				fail(err)
				return
			}
			program, err := compiled.file(ctx, s.Program.Name)
			if err != nil {
				fail(err)
				return
			}
			step := ctr.WithMountedFile(s.Program.Path, program, roFile).
				WithExec([]string{"/w/unit", "script-run", "/rec/" + s.Name + ".json", s.Out, s.Dir}, bare)
			status, err := step.File("/res/status").Contents(ctx)
			if err != nil {
				fail(execFailure(err))
				return
			}
			if status = strings.TrimSpace(status); status != "0" {
				ran[i].status = status
				return
			}
			if ran[i].printed, err = step.File("/res/stdout").Contents(ctx); err != nil {
				fail(err)
				return
			}
			// KeyByContent hashes the path too; archive under s.Key+".tar" so later plans share the key.
			named := dag.Directory().WithFile(s.Key+".tar", step.File("/res/out.tar"))
			if ran[i].archive, err = named.File(s.Key+".tar").Sync(ctx, byDigest); err != nil {
				fail(err)
			}
		}()
	}
	wg.Wait()
	return ran, errors.Join(errs...)
}
