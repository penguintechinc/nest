//go:build record

package handler

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"go.uber.org/zap"
	"sigs.k8s.io/controller-runtime/pkg/client"

	"github.com/penguintechinc/nest/services/gateway/internal/claims"
	"github.com/penguintechinc/nest/services/gateway/internal/config"
)

const (
	gdTenant      = "t1"
	gdOtherTenant = "t2"
)

var gdScopes = []string{"*:read", "*:write", "*:admin"}

// gdFamily describes one CRD route family and the type vocabulary it accepts.
type gdFamily struct {
	name      string
	segment   string
	okType    string
	wrongType string // "" when the family performs no type-kind validation on create
	distract  string // a type in the tenant that the family's list/get must filter out ("" = none)
	list      func(config.Config, *zap.Logger) http.HandlerFunc
	get       func(config.Config, *zap.Logger) http.HandlerFunc
	create    func(config.Config, *zap.Logger) http.HandlerFunc
	del       func(config.Config, *zap.Logger) http.HandlerFunc
}

var gdFamilies = []gdFamily{
	{"storage", "resources", "object", "postgres", "postgres", storageListHandler, storageGetHandler, storageCreateHandler, storageDeleteHandler},
	{"databases", "databases", "postgres", "object", "object", dbListHandler, dbGetHandler, dbCreateHandler, dbDeleteHandler},
	{"engines", "engines", "kafka", "postgres", "postgres", extListHandler, extGetHandler, extCreateHandler, extDeleteHandler},
	{"warehouses", "warehouses", "warehouse/trino", "postgres", "postgres", warehouseListHandler, warehouseGetHandler, warehouseCreateHandler, warehouseDeleteHandler},
	{"dataresources", "dataresources", "postgres", "", "", dataresourceListHandler, dataresourceGetHandler, dataresourceCreateHandler, dataresourceDeleteHandler},
}

type gdRequest struct {
	Method string      `json:"method"`
	Path   string      `json:"path"`
	Body   interface{} `json:"body"`
	Scopes []string    `json:"scopes"`
	Tenant string      `json:"tenant"`
}

type gdResponse struct {
	Status  int               `json:"status"`
	Headers map[string]string `json:"headers"`
	Body    interface{}       `json:"body"`
}

type gdGolden struct {
	Request  gdRequest  `json:"request"`
	Response gdResponse `json:"response"`
}

type gdCase struct {
	op, name string
	method   string
	path     string // path under /api/v1/tenants/<tid>/<segment>, incl. query
	body     interface{}
	tenant   string // claims tenant (default gdTenant)
	seed     func(f gdFamily) []client.Object
}

func gdSeedTwo(f gdFamily) []client.Object {
	objs := []client.Object{
		makeDataResource("alpha", gdTenant, f.okType),
		makeDataResource("beta", gdTenant, f.okType),
		makeDataResource("zulu", gdOtherTenant, f.okType),
	}
	if f.distract != "" {
		objs = append(objs, makeDataResource("distractor", gdTenant, f.distract))
	}
	return objs
}

func gdSeedOne(f gdFamily) []client.Object {
	return []client.Object{makeDataResource("alpha", gdTenant, f.okType)}
}

func gdCases(f gdFamily) []gdCase {
	base := "/api/v1/tenants/" + gdTenant + "/" + f.segment
	cases := []gdCase{
		{"list", "empty", "GET", base, nil, "", nil},
		{"list", "two_items", "GET", base, nil, "", gdSeedTwo},
		{"list", "limit1_offset1", "GET", base + "?limit=1&offset=1", nil, "", gdSeedTwo},
		{"list", "tenant_mismatch", "GET", base, nil, gdOtherTenant, gdSeedTwo},
		{"get", "found", "GET", base + "/alpha", nil, "", gdSeedOne},
		{"get", "not_found", "GET", base + "/missing", nil, "", nil},
		{"create", "accepted", "POST", base, map[string]interface{}{"name": "new-one", "type": f.okType}, "", nil},
		{"create", "conflict", "POST", base, map[string]interface{}{"name": "alpha", "type": f.okType}, "", gdSeedOne},
		{"create", "missing_name", "POST", base, map[string]interface{}{"type": f.okType}, "", nil},
		{"create", "missing_type", "POST", base, map[string]interface{}{"name": "new-one"}, "", nil},
		{"create", "bad_json", "POST", base, "{not json", "", nil},
		{"delete", "accepted", "DELETE", base + "/alpha", nil, "", gdSeedOne},
		{"delete", "not_found", "DELETE", base + "/missing", nil, "", nil},
		{"delete", "tenant_mismatch", "DELETE", base + "/alpha", nil, gdOtherTenant, gdSeedOne},
	}
	if f.wrongType != "" {
		cases = append(cases,
			gdCase{"create", "wrong_kind_type", "POST", base, map[string]interface{}{"name": "new-one", "type": f.wrongType}, "", nil},
			gdCase{"get", "wrong_kind_404", "GET", base + "/other", nil, "", func(f gdFamily) []client.Object {
				return []client.Object{makeDataResource("other", gdTenant, f.wrongType)}
			}},
		)
	}
	return cases
}

// gdMux registers one family's four handlers on a stdlib mux so PathValue resolves like prod.
func gdMux(f gdFamily, cfg config.Config, log *zap.Logger) http.Handler {
	mux := http.NewServeMux()
	p := "/api/v1/tenants/{tid}/" + f.segment
	mux.HandleFunc("GET "+p, f.list(cfg, log))
	mux.HandleFunc("GET "+p+"/{name}", f.get(cfg, log))
	mux.HandleFunc("POST "+p, f.create(cfg, log))
	mux.HandleFunc("DELETE "+p+"/{name}", f.del(cfg, log))
	return mux
}

// TestRecordRouteGoldens records the per-route golden corpus against the fake K8s client and
// writes $GOLDEN_DIR/routes/<family>__<op>__<case>.json (sorted keys, no timestamps/UIDs).
func TestRecordRouteGoldens(t *testing.T) {
	outDir := os.Getenv("GOLDEN_DIR")
	if outDir == "" {
		t.Fatal("GOLDEN_DIR must be set (use scripts/record-gateway-goldens.sh)")
	}
	routesDir := filepath.Join(outDir, "routes")
	if err := os.MkdirAll(routesDir, 0o755); err != nil {
		t.Fatal(err)
	}
	log := zap.NewNop()
	written := 0
	for _, f := range gdFamilies {
		for _, c := range gdCases(f) {
			var objs []client.Object
			if c.seed != nil {
				objs = c.seed(f)
			}
			cfg := config.Config{K8sClient: makeFakeK8sClient(objs...)}
			tenant := c.tenant
			if tenant == "" {
				tenant = gdTenant
			}

			var bodyStr string
			switch b := c.body.(type) {
			case nil:
			case string:
				bodyStr = b
			default:
				raw, _ := json.Marshal(b)
				bodyStr = string(raw)
			}
			req := httptest.NewRequest(c.method, c.path, strings.NewReader(bodyStr))
			req = req.WithContext(claims.WithClaims(req.Context(), &claims.Claims{
				Subject: "user1", Tenant: tenant, Scopes: gdScopes,
			}))
			rec := httptest.NewRecorder()
			gdMux(f, cfg, log).ServeHTTP(rec, req)

			var respBody interface{}
			if err := json.Unmarshal(rec.Body.Bytes(), &respBody); err != nil {
				t.Fatalf("%s/%s/%s: response is not JSON: %v (%q)", f.name, c.op, c.name, err, rec.Body.String())
			}
			headers := map[string]string{}
			if loc := rec.Header().Get("Location"); loc != "" {
				headers["Location"] = loc
			}
			var reqBody interface{}
			if c.body != nil {
				if s, ok := c.body.(string); ok {
					reqBody = s
				} else {
					reqBody = c.body
				}
			}
			g := gdGolden{
				Request:  gdRequest{Method: c.method, Path: c.path, Body: reqBody, Scopes: gdScopes, Tenant: tenant},
				Response: gdResponse{Status: rec.Code, Headers: headers, Body: respBody},
			}
			raw, err := gdMarshal(g)
			if err != nil {
				t.Fatal(err)
			}
			name := f.name + "__" + c.op + "__" + c.name + ".json"
			if err := os.WriteFile(filepath.Join(routesDir, name), append(raw, '\n'), 0o644); err != nil {
				t.Fatal(err)
			}
			written++
		}
	}
	if written == 0 {
		t.Fatal("zero route goldens recorded")
	}
	t.Logf("recorded %d route goldens", written)
}

// gdMarshal renders v as indented JSON with HTML escaping off (keeps "&" literal) and map keys sorted.
func gdMarshal(v interface{}) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(v); err != nil {
		return nil, err
	}
	return bytes.TrimRight(buf.Bytes(), "\n"), nil
}
