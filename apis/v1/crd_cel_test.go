package v1

import (
	"os"
	"reflect"
	"regexp"
	"sort"
	"strings"
	"testing"

	"sigs.k8s.io/yaml"
)

// TestCRDCELMatchesMapping asserts the CRD's x-kubernetes-validations CEL rule
// enforces exactly the same type∈category membership as categories.yaml, so the
// admission rule can never drift from the Go SSOT.
func TestCRDCELMatchesMapping(t *testing.T) {
	crd, err := os.ReadFile("../../k8s/kustomize/base/crds/dataresource.yaml")
	if err != nil {
		t.Fatalf("read CRD: %v", err)
	}
	body := string(crd)

	// For each category, extract the `self.type in ['a','b',...]` list the CEL
	// rule declares, and compare it (as a set) to the SSOT.
	for _, cat := range AllCategories() {
		re := regexp.MustCompile(`self\.category == '` + string(cat) + `' && self\.type in \[([^\]]*)\]`)
		m := re.FindStringSubmatch(body)
		if m == nil {
			t.Fatalf("CRD CEL missing a membership clause for category %q", cat)
		}
		got := parseCELList(m[1])
		want := TypesForCategory(cat)
		sort.Strings(got)
		if strings.Join(got, ",") != strings.Join(want, ",") {
			t.Fatalf("category %q CEL types %v != SSOT %v", cat, got, want)
		}
	}
}

// TestStreamingCategoryIncludesValkeyStream asserts the streaming category's
// SSOT membership and CRD CEL clause both include valkey-stream alongside
// kafka (Phase 1 svc-streaming Task 6: Valkey Streams strangler engine).
func TestStreamingCategoryIncludesValkeyStream(t *testing.T) {
	want := []string{"kafka", "valkey-stream"}
	got := TypesForCategory(CategoryStreaming)
	if strings.Join(got, ",") != strings.Join(want, ",") {
		t.Fatalf("TypesForCategory(CategoryStreaming) = %v, want %v", got, want)
	}

	crd, err := os.ReadFile("../../k8s/kustomize/base/crds/dataresource.yaml")
	if err != nil {
		t.Fatalf("read CRD: %v", err)
	}
	body := string(crd)
	re := regexp.MustCompile(`self\.category == 'streaming' && self\.type in \[([^\]]*)\]`)
	m := re.FindStringSubmatch(body)
	if m == nil {
		t.Fatalf("CRD CEL missing streaming membership clause")
	}
	gotCEL := parseCELList(m[1])
	sort.Strings(gotCEL)
	if strings.Join(gotCEL, ",") != strings.Join(want, ",") {
		t.Fatalf("CRD CEL streaming types %v != %v", gotCEL, want)
	}
}

func parseCELList(s string) []string {
	var out []string
	for _, part := range strings.Split(s, ",") {
		p := strings.TrimSpace(part)
		p = strings.Trim(p, "'")
		if p != "" {
			out = append(out, p)
		}
	}
	return out
}

// crdSchemaProps loads the DataResource CRD and returns the top-level
// spec/status schema property maps of the first served version.
func crdSchemaProps(t *testing.T) (spec, status map[string]any) {
	t.Helper()
	raw, err := os.ReadFile("../../k8s/kustomize/base/crds/dataresource.yaml")
	if err != nil {
		t.Fatalf("read CRD: %v", err)
	}
	var crd map[string]any
	if err := yaml.Unmarshal(raw, &crd); err != nil {
		t.Fatalf("parse CRD: %v", err)
	}
	versions := dig(t, crd, "spec", "versions").([]any)
	v0 := versions[0].(map[string]any)
	props := dig(t, v0, "schema", "openAPIV3Schema", "properties").(map[string]any)
	spec = dig(t, props, "spec", "properties").(map[string]any)
	status = dig(t, props, "status", "properties").(map[string]any)
	return spec, status
}

// dig walks nested map[string]any by key path, failing the test on a miss.
func dig(t *testing.T, m map[string]any, path ...string) any {
	t.Helper()
	var cur any = m
	for _, k := range path {
		mm, ok := cur.(map[string]any)
		if !ok {
			t.Fatalf("path %v: %q parent is not a map", path, k)
		}
		cur, ok = mm[k]
		if !ok {
			t.Fatalf("CRD schema missing %v (at %q)", path, k)
		}
	}
	return cur
}

// jsonFieldNames returns the json tag names of every field of struct type t.
func jsonFieldNames(t reflect.Type) []string {
	var out []string
	for i := 0; i < t.NumField(); i++ {
		name := strings.Split(t.Field(i).Tag.Get("json"), ",")[0]
		if name != "" && name != "-" {
			out = append(out, name)
		}
	}
	return out
}

// TestCRDSchemaCoversGoSpecFields guards against API-server pruning: every
// json field the Go types declare for external config and status must exist in
// the CRD schema, and spec.deletionPolicy must be Retain|Delete defaulting to Retain.
func TestCRDSchemaCoversGoSpecFields(t *testing.T) {
	spec, status := crdSchemaProps(t)

	dp := dig(t, spec, "deletionPolicy").(map[string]any)
	if got := dp["default"]; got != "Retain" {
		t.Errorf("deletionPolicy default = %v, want Retain", got)
	}
	if got, _ := dp["enum"].([]any); len(got) != 2 || got[0] != "Retain" || got[1] != "Delete" {
		t.Errorf("deletionPolicy enum = %v, want [Retain Delete]", dp["enum"])
	}

	ext := dig(t, spec, "external", "properties").(map[string]any)
	for _, k := range []string{"blockVolume", "objectBucket", "extra"} {
		if _, ok := ext[k]; !ok {
			t.Errorf("CRD spec.external missing %q", k)
		}
	}
	for _, k := range []string{"volumeId", "observedGeneration"} {
		if _, ok := status[k]; !ok {
			t.Errorf("CRD status missing %q", k)
		}
	}

	examined := 0
	check := func(label string, typ reflect.Type, props map[string]any) {
		for _, f := range jsonFieldNames(typ) {
			examined++
			if _, ok := props[f]; !ok {
				t.Errorf("%s: Go field json %q absent from CRD schema (would be pruned)", label, f)
			}
		}
	}
	check("ExternalSpec", reflect.TypeOf(ExternalSpec{}), ext)
	check("DataResourceStatus", reflect.TypeOf(DataResourceStatus{}), status)
	check("BlockVolumeConfig", reflect.TypeOf(BlockVolumeConfig{}),
		dig(t, ext, "blockVolume", "properties").(map[string]any))
	check("ObjectBucketConfig", reflect.TypeOf(ObjectBucketConfig{}),
		dig(t, ext, "objectBucket", "properties").(map[string]any))
	t.Logf("examined %d json fields", examined)
	if examined == 0 {
		t.Fatal("0 fields examined")
	}
}
