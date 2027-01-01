package v1

import (
	"go/ast"
	"go/parser"
	"go/token"
	"path/filepath"
	"sort"
	"strconv"
	"testing"
)

// controllerSource is the reconcile file whose type-dispatch switches are the
// live authority for which spec.type values the controller handles.
const controllerSource = "../../services/k8s-controller/controllers/dataresource_controller.go"

// controllerSwitchTypes parses the k8s-controller reconcile source and returns
// the exact, deduplicated set of spec.type values its `switch dr.Spec.Type`
// statements dispatch. Deriving the set from source (rather than a
// hand-maintained copy) means a type added to the controller switch but missing
// from categories.yaml is caught by the sync tests below.
func controllerSwitchTypes(t *testing.T) []string {
	t.Helper()

	fset := token.NewFileSet()
	file, err := parser.ParseFile(fset, filepath.FromSlash(controllerSource), nil, 0)
	if err != nil {
		t.Fatalf("parse controller source %q: %v", controllerSource, err)
	}

	// isSpecType reports whether an expression is `<x>.Spec.Type`.
	isSpecType := func(e ast.Expr) bool {
		outer, ok := e.(*ast.SelectorExpr)
		if !ok || outer.Sel.Name != "Type" {
			return false
		}
		inner, ok := outer.X.(*ast.SelectorExpr)
		return ok && inner.Sel.Name == "Spec"
	}

	seen := map[string]bool{}
	ast.Inspect(file, func(n ast.Node) bool {
		sw, ok := n.(*ast.SwitchStmt)
		if !ok || sw.Tag == nil || !isSpecType(sw.Tag) {
			return true
		}
		for _, stmt := range sw.Body.List {
			clause, ok := stmt.(*ast.CaseClause)
			if !ok {
				continue
			}
			for _, expr := range clause.List {
				lit, ok := expr.(*ast.BasicLit)
				if !ok || lit.Kind != token.STRING {
					continue
				}
				val, err := strconv.Unquote(lit.Value)
				if err != nil {
					t.Fatalf("unquote case literal %q: %v", lit.Value, err)
				}
				seen[val] = true
			}
		}
		return true
	})

	if len(seen) == 0 {
		t.Fatalf("no `switch dr.Spec.Type` case types found in %q", controllerSource)
	}

	out := make([]string, 0, len(seen))
	for ty := range seen {
		out = append(out, ty)
	}
	sort.Strings(out)
	return out
}

// rustOwnedTypes mirrors the Go rustOwnedTypes() helper: types handed to the
// Rust services (Phase 1+ strangler) which the Go controller skips. They
// still need a category in the mapping.
var rustOwnedTypes = []string{"valkey-stream", "ferretdb", "widecolumn", "queue", "warehouse/duckdb"}

// allDispatchedTypes is every type some controller (Go or Rust) owns; the
// mapping must cover all of them and nothing else.
func allDispatchedTypes(t *testing.T) []string {
	t.Helper()
	out := append(append([]string{}, controllerSwitchTypes(t)...), rustOwnedTypes...)
	// External cloud types are not switch-dispatched in-cluster but are
	// category members (closes the origination=external gate bypass).
	for ty := range CloudStorageTypes {
		out = append(out, ty)
	}
	return out
}

func TestEveryControllerTypeHasCategory(t *testing.T) {
	for _, ty := range allDispatchedTypes(t) {
		if _, ok := CategoryForType(ty); !ok {
			t.Fatalf("type %q dispatched by the controller switch has no category in categories.yaml", ty)
		}
	}
}

func TestNoUnknownTypesInMapping(t *testing.T) {
	known := map[string]bool{}
	for _, ty := range allDispatchedTypes(t) {
		known[ty] = true
	}
	for ty := range TypeToCategory {
		if !known[ty] {
			t.Fatalf("mapping has type %q not dispatched by the controller switch", ty)
		}
	}
}

func TestCategoryForType(t *testing.T) {
	got, ok := CategoryForType("clickhouse")
	if !ok || got != CategoryAnalytics {
		t.Fatalf("clickhouse: got (%q,%v), want (analytics,true)", got, ok)
	}
	if _, ok := CategoryForType("nonexistent"); ok {
		t.Fatalf("nonexistent type should not resolve")
	}
}

func TestTypesForCategory(t *testing.T) {
	got := TypesForCategory(CategoryDatabase)
	expected := []string{"ferretdb", "keyvalue", "mariadb", "mysql", "postgres", "rockfs", "timeseries", "vector", "widecolumn"}
	if len(got) != len(expected) {
		t.Fatalf("TypesForCategory(CategoryDatabase): got %d types, want %d", len(got), len(expected))
	}
	for i, exp := range expected {
		if got[i] != exp {
			t.Fatalf("TypesForCategory(CategoryDatabase): index %d: got %q, want %q", i, got[i], exp)
		}
	}
}

func TestAllCategories(t *testing.T) {
	got := AllCategories()
	expected := []Category{
		CategoryDatabase, CategoryObject, CategoryVolume,
		CategoryStreaming, CategorySearch, CategoryAnalytics,
	}
	if len(got) != len(expected) {
		t.Fatalf("AllCategories(): got %d categories, want %d", len(got), len(expected))
	}
	for i, exp := range expected {
		if got[i] != exp {
			t.Fatalf("AllCategories(): index %d: got %q, want %q", i, got[i], exp)
		}
	}
}

func TestAllCategoriesAreClosed(t *testing.T) {
	validCats := make(map[Category]bool)
	for _, c := range AllCategories() {
		validCats[c] = true
	}
	for _, c := range TypeToCategory {
		if !validCats[c] {
			t.Fatalf("TypeToCategory contains %q which is not in AllCategories()", c)
		}
	}
}

// regression: external cloud storage types must belong to object/volume so the
// category gate cannot be bypassed via origination=external.
func TestCloudStorageTypesBelongToObjectVolume(t *testing.T) {
	blocks := []string{"ebs", "azure-disk", "gcp-disk", "do-volume", "vultr-block", "linode-block"}
	objs := []string{"s3", "gcs", "azure-blob", "do-spaces", "vultr-object", "linode-object", "s3-compat"}
	for _, ty := range blocks {
		if c, ok := CategoryForType(ty); !ok || c != CategoryVolume {
			t.Fatalf("%s -> %v,%v want volume", ty, c, ok)
		}
	}
	for _, ty := range objs {
		if c, ok := CategoryForType(ty); !ok || c != CategoryObject {
			t.Fatalf("%s -> %v,%v want object", ty, c, ok)
		}
	}
	if got := len(blocks) + len(objs); got != 13 || len(CloudStorageTypes) != 13 {
		t.Fatalf("denominator: listed=%d CloudStorageTypes=%d, want 13", got, len(CloudStorageTypes))
	}
	for ty := range CloudStorageTypes {
		if _, ok := CategoryForType(ty); !ok {
			t.Fatalf("cloud type %s missing from SSOT", ty)
		}
	}
}
