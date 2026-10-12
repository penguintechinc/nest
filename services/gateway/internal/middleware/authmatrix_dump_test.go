//go:build record

package middleware_test

import (
	"bytes"
	"crypto"
	"crypto/hmac"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"
	"time"

	"go.uber.org/zap"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"

	nestv1 "github.com/penguintechinc/nest/apis/v1"
	"github.com/penguintechinc/nest/services/gateway/internal/claims"
	"github.com/penguintechinc/nest/services/gateway/internal/config"
	"github.com/penguintechinc/nest/services/gateway/internal/handler"
)

const (
	amIssuer    = "https://test-issuer"
	amAudience  = "nest"
	amTenant    = "t1"
	amKid       = "golden-key"
	amFullScope = "*:read *:write *:admin"
)

// matrixEntry is one recorded (token_kind x route) outcome of the real gateway chain.
type matrixEntry struct {
	Case            string  `json:"case"`
	TokenKind       string  `json:"token_kind"`
	Method          string  `json:"method"`
	Path            string  `json:"path"`
	Status          int     `json:"status"`
	WWWAuthenticate *string `json:"www_authenticate"`
	ScopeDecision   string  `json:"scope_decision"`
}

type amRoute struct {
	Label  string
	Method string
	Path   string
	Body   string
}

// amRoutes holds one representative route per family and per method class.
var amRoutes = []amRoute{
	{"storage_list", "GET", "/api/v1/tenants/t1/resources", ""},
	{"storage_create", "POST", "/api/v1/tenants/t1/resources", `{"name":"am-store","type":"object"}`},
	{"storage_delete", "DELETE", "/api/v1/tenants/t1/resources/am-store", ""},
	{"databases_list", "GET", "/api/v1/tenants/t1/databases", ""},
	{"databases_create", "POST", "/api/v1/tenants/t1/databases", `{"name":"am-db","type":"postgres"}`},
	{"engines_list", "GET", "/api/v1/tenants/t1/engines", ""},
	{"warehouses_list", "GET", "/api/v1/tenants/t1/warehouses", ""},
	{"dataresources_list", "GET", "/api/v1/tenants/t1/dataresources", ""},
	{"dataresources_patch", "PATCH", "/api/v1/tenants/t1/dataresources/am-dr", `{"x":1}`},
	{"dataresources_delete", "DELETE", "/api/v1/tenants/t1/dataresources/am-dr", ""},
	{"query_post", "POST", "/api/v1/query", `{"resource":"am-dr","sql":"select 1"}`},
	{"volumes_get", "GET", "/api/v1/volumes/am-vol", ""},
	{"objects_put", "PUT", "/api/v1/objects/am-res/am-bucket/am-key", `{}`},
}

type amTokenSpec struct {
	scope     *string
	tenant    string
	iss       string
	aud       string
	expOffset int64
	nbfOffset *int64
}

// newAMFakeClient returns an empty controller-runtime fake client with the Nest scheme registered.
func newAMFakeClient(t *testing.T) client.Client {
	t.Helper()
	scheme := runtime.NewScheme()
	if err := nestv1.AddToScheme(scheme); err != nil {
		t.Fatal(err)
	}
	return fake.NewClientBuilder().WithScheme(scheme).Build()
}

func strp(s string) *string { return &s }

func b64(b []byte) string { return base64.RawURLEncoding.EncodeToString(b) }

type amSigner struct {
	key *rsa.PrivateKey
}

func (s *amSigner) jwksHandler() http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]interface{}{"keys": []map[string]string{{
			"kty": "RSA", "kid": amKid, "alg": "RS256", "use": "sig",
			"n": b64(s.key.PublicKey.N.Bytes()),
			"e": b64(big.NewInt(int64(s.key.PublicKey.E)).Bytes()),
		}}})
	})
}

func (s *amSigner) sign(header, payload map[string]interface{}) string {
	hb, _ := json.Marshal(header)
	pb, _ := json.Marshal(payload)
	msg := b64(hb) + "." + b64(pb)
	h := sha256.Sum256([]byte(msg))
	sig, _ := rsa.SignPKCS1v15(rand.Reader, s.key, crypto.SHA256, h[:])
	return msg + "." + b64(sig)
}

func (s *amSigner) payload(sp amTokenSpec) map[string]interface{} {
	now := time.Now().Unix()
	p := map[string]interface{}{
		"sub": "user1", "iat": now, "exp": now + sp.expOffset,
		"iss": sp.iss, "aud": sp.aud,
	}
	if sp.tenant != "" {
		p["tenant"] = sp.tenant
	}
	if sp.scope != nil {
		p["scope"] = *sp.scope
	}
	if sp.nbfOffset != nil {
		p["nbf"] = now + *sp.nbfOffset
	}
	return p
}

func (s *amSigner) rs256(sp amTokenSpec) string {
	return s.sign(map[string]interface{}{"alg": "RS256", "typ": "JWT", "kid": amKid}, s.payload(sp))
}

func baseSpec(scope string) amTokenSpec {
	return amTokenSpec{scope: strp(scope), tenant: amTenant, iss: amIssuer, aud: amAudience, expOffset: 3600}
}

// amCase yields the Authorization header value (empty + present=false means header omitted).
type amCase struct {
	kind   string
	header func(s *amSigner) (value string, present bool)
}

func bearer(f func(s *amSigner) string) func(s *amSigner) (string, bool) {
	return func(s *amSigner) (string, bool) { return "Bearer " + f(s), true }
}

func amCases() []amCase {
	future := int64(3600)
	return []amCase{
		{"valid", bearer(func(s *amSigner) string { return s.rs256(baseSpec(amFullScope)) })},
		{"expired", bearer(func(s *amSigner) string {
			sp := baseSpec(amFullScope)
			sp.expOffset = -1000
			return s.rs256(sp)
		})},
		{"not_yet_valid", bearer(func(s *amSigner) string {
			sp := baseSpec(amFullScope)
			sp.nbfOffset = &future
			return s.rs256(sp)
		})},
		{"wrong_iss", bearer(func(s *amSigner) string {
			sp := baseSpec(amFullScope)
			sp.iss = "https://evil-issuer"
			return s.rs256(sp)
		})},
		{"wrong_aud", bearer(func(s *amSigner) string {
			sp := baseSpec(amFullScope)
			sp.aud = "other-service"
			return s.rs256(sp)
		})},
		{"bad_signature", bearer(func(s *amSigner) string {
			tok := s.rs256(baseSpec(amFullScope))
			i := strings.LastIndex(tok, ".")
			sig := []byte(tok[i+1:])
			if sig[0] == 'A' {
				sig[0] = 'B'
			} else {
				sig[0] = 'A'
			}
			return tok[:i+1] + string(sig)
		})},
		{"alg_none", bearer(func(s *amSigner) string {
			hb, _ := json.Marshal(map[string]interface{}{"alg": "none", "typ": "JWT", "kid": amKid})
			pb, _ := json.Marshal(s.payload(baseSpec(amFullScope)))
			return b64(hb) + "." + b64(pb) + "."
		})},
		{"alg_hs256", bearer(func(s *amSigner) string {
			hb, _ := json.Marshal(map[string]interface{}{"alg": "HS256", "typ": "JWT", "kid": amKid})
			pb, _ := json.Marshal(s.payload(baseSpec(amFullScope)))
			msg := b64(hb) + "." + b64(pb)
			mac := hmac.New(sha256.New, s.key.PublicKey.N.Bytes())
			mac.Write([]byte(msg))
			return msg + "." + b64(mac.Sum(nil))
		})},
		{"truncated", bearer(func(s *amSigner) string {
			tok := s.rs256(baseSpec(amFullScope))
			return tok[:strings.LastIndex(tok, ".")]
		})},
		{"empty_bearer", func(*amSigner) (string, bool) { return "Bearer ", true }},
		{"no_header", func(*amSigner) (string, bool) { return "", false }},
		{"basic_scheme", func(*amSigner) (string, bool) { return "Basic dXNlcjpwYXNz", true }},
		{"missing_tenant", bearer(func(s *amSigner) string {
			sp := baseSpec(amFullScope)
			sp.tenant = ""
			return s.rs256(sp)
		})},
		{"missing_scope", bearer(func(s *amSigner) string {
			sp := baseSpec("")
			sp.scope = nil
			return s.rs256(sp)
		})},
		{"scope_wildcard_read_on_write", bearer(func(s *amSigner) string { return s.rs256(baseSpec("*:read")) })},
		{"scope_admin_action", bearer(func(s *amSigner) string { return s.rs256(baseSpec("databases:admin")) })},
		{"scope_cross_resource", bearer(func(s *amSigner) string { return s.rs256(baseSpec("analytics:write")) })},
	}
}

// TestRecordAuthMatrix drives the real gateway auth chain (NewMux: OIDC then scope) for every
// token_kind x representative route and writes the outcome corpus to $GOLDEN_DIR/auth_matrix.json.
func TestRecordAuthMatrix(t *testing.T) {
	outDir := os.Getenv("GOLDEN_DIR")
	if outDir == "" {
		t.Fatal("GOLDEN_DIR must be set (use scripts/record-gateway-goldens.sh)")
	}
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	signer := &amSigner{key: key}
	jwks := httptest.NewServer(signer.jwksHandler())
	defer jwks.Close()

	var entries []matrixEntry
	for _, c := range amCases() {
		for _, rt := range amRoutes {
			claims.ResetCacheForTesting()
			cfg := config.Config{
				OIDCJwksURL: jwks.URL, OIDCAudience: amAudience, OIDCIssuer: amIssuer,
				K8sClient: newAMFakeClient(t),
			}
			mux := handler.NewMux(cfg, zap.NewNop())

			req := httptest.NewRequest(rt.Method, rt.Path, strings.NewReader(rt.Body))
			if rt.Body != "" {
				req.Header.Set("Content-Type", "application/json")
			}
			if v, present := c.header(signer); present {
				req.Header.Set("Authorization", v)
			}
			rec := httptest.NewRecorder()
			mux.ServeHTTP(rec, req)

			var wwwAuth *string
			if v := rec.Header().Get("WWW-Authenticate"); v != "" {
				wwwAuth = strp(v)
			}
			decision := "allow"
			respBody := rec.Body.String()
			if rec.Code == http.StatusUnauthorized ||
				(rec.Code == http.StatusForbidden && strings.HasPrefix(respBody, "forbidden:")) {
				decision = "deny"
			}
			entries = append(entries, matrixEntry{
				Case: c.kind + "__" + rt.Label, TokenKind: c.kind,
				Method: rt.Method, Path: rt.Path, Status: rec.Code,
				WWWAuthenticate: wwwAuth, ScopeDecision: decision,
			})
		}
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].Case < entries[j].Case })
	if len(entries) == 0 {
		t.Fatal("zero auth cases recorded")
	}
	raw, err := amMarshal(entries)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(outDir, "auth_matrix.json"), append(raw, '\n'), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("recorded %d auth cases", len(entries))
}

// amMarshal renders v as indented JSON with HTML escaping off (keeps "&" literal) and map keys sorted.
func amMarshal(v interface{}) ([]byte, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(v); err != nil {
		return nil, err
	}
	return bytes.TrimRight(buf.Bytes(), "\n"), nil
}
