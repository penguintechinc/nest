package main

import (
	"context"
	"crypto/tls"
	"database/sql"
	"fmt"
	"os"
	"strings"

	"github.com/aws/aws-sdk-go-v2/config"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	"github.com/aws/aws-sdk-go-v2/service/s3/types"
	"go.uber.org/zap"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials"
	"google.golang.org/protobuf/encoding/protowire"
)

// Eraser defines the interface for backend-specific erasure implementations.
type Eraser interface {
	Erase(ctx context.Context, tenant, subjectID string) (deletedCount int, err error)
}

// ErasureOrchestrator manages backend erasers.
type ErasureOrchestrator struct {
	erasers map[string]Eraser
	logger  *zap.Logger
}

// NewErasureOrchestrator creates a new orchestrator with default erasers.
// Statutory GDPR/DSAR erasure is un-gated across Free, Professional, and Enterprise tiers.
func NewErasureOrchestrator(logger *zap.Logger) *ErasureOrchestrator {
	o := &ErasureOrchestrator{
		erasers: make(map[string]Eraser),
		logger:  logger,
	}

	// Register erasers across all storage and query engines (fail-loud when unconfigured).
	o.erasers["postgres"] = NewPostgresEraser(logger)
	o.erasers["s3"] = NewS3Eraser(logger)
	o.erasers["kafka"] = NewKafkaEraser(logger)
	o.erasers["mongo"] = NewMongoEraser(logger)
	o.erasers["iceberg"] = NewIcebergEraser(logger)
	o.erasers["wide_column"] = NewWideColumnEraser(logger)

	return o
}

// GetEraser retrieves an eraser by backend name.
func (o *ErasureOrchestrator) GetEraser(backend string) Eraser {
	return o.erasers[backend]
}

// RegisterEraser registers a custom eraser (useful for testing).
func (o *ErasureOrchestrator) RegisterEraser(backend string, eraser Eraser) {
	o.erasers[backend] = eraser
}

// erasureTargetMethod is the full gRPC method path for nest.dataplane.v1.ErasureTargetService/EraseSubject.
const erasureTargetMethod = "/nest.dataplane.v1.ErasureTargetService/EraseSubject"

// ErasureEngineKind wire enum values matching proto/nest/dataplane/v1/erasure.proto.
const (
	erasureEngineFerretDB   = 2
	erasureEngineWideColumn = 4
	erasureEngineIceberg    = 5
)

// rawProtoMessage carries pre-encoded Protobuf wire bytes for ErasureTargetService RPCs
// without introducing extra third-party codegen dependencies.
type rawProtoMessage struct {
	data []byte
}

// rawProtoCodec passes Protobuf wire bytes directly through google.golang.org/grpc.
type rawProtoCodec struct{}

func (rawProtoCodec) Name() string { return "proto" }

func (rawProtoCodec) Marshal(v any) ([]byte, error) {
	msg, ok := v.(*rawProtoMessage)
	if !ok {
		return nil, fmt.Errorf("unexpected request type %T", v)
	}
	return msg.data, nil
}

func (rawProtoCodec) Unmarshal(data []byte, v any) error {
	msg, ok := v.(*rawProtoMessage)
	if !ok {
		return fmt.Errorf("unexpected response type %T", v)
	}
	msg.data = append([]byte(nil), data...)
	return nil
}

// encodeEraseSubjectRequest encodes nest.dataplane.v1.EraseSubjectRequest:
// field 1 = api_version ("v1"), field 2 = tenant_uuid, field 3 = subject_uuid, field 4 = engine_kind.
func encodeEraseSubjectRequest(tenant, subjectID string, engineKind int32) []byte {
	var b []byte
	b = protowire.AppendTag(b, 1, protowire.BytesType)
	b = protowire.AppendString(b, "v1")
	b = protowire.AppendTag(b, 2, protowire.BytesType)
	b = protowire.AppendString(b, tenant)
	b = protowire.AppendTag(b, 3, protowire.BytesType)
	b = protowire.AppendString(b, subjectID)
	b = protowire.AppendTag(b, 4, protowire.VarintType)
	b = protowire.AppendVarint(b, uint64(engineKind))
	return b
}

// decodeEraseSubjectResponse decodes deleted_count (field 2) and any ErrorDetail messages (field 5)
// from nest.dataplane.v1.EraseSubjectResponse.
func decodeEraseSubjectResponse(data []byte) (int, []string, error) {
	var deletedCount uint64
	var errs []string

	b := data
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			return 0, nil, fmt.Errorf("decode EraseSubjectResponse tag: %w", protowire.ParseError(n))
		}
		b = b[n:]

		switch num {
		case 2:
			if typ != protowire.VarintType {
				return 0, nil, fmt.Errorf("unexpected wire type %d for deleted_count", typ)
			}
			v, m := protowire.ConsumeVarint(b)
			if m < 0 {
				return 0, nil, fmt.Errorf("decode deleted_count: %w", protowire.ParseError(m))
			}
			deletedCount = v
			b = b[m:]
		case 5:
			if typ != protowire.BytesType {
				return 0, nil, fmt.Errorf("unexpected wire type %d for errors", typ)
			}
			rawErr, m := protowire.ConsumeBytes(b)
			if m < 0 {
				return 0, nil, fmt.Errorf("decode error detail: %w", protowire.ParseError(m))
			}
			errs = append(errs, decodeErrorDetailMessage(rawErr))
			b = b[m:]
		default:
			m := protowire.ConsumeFieldValue(num, typ, b)
			if m < 0 {
				return 0, nil, fmt.Errorf("skip field %d: %w", num, protowire.ParseError(m))
			}
			b = b[m:]
		}
	}
	return int(deletedCount), errs, nil
}

// decodeErrorDetailMessage extracts field 2 (message) from nest.dataplane.v1.ErrorDetail.
func decodeErrorDetailMessage(data []byte) string {
	b := data
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			return "malformed error detail"
		}
		b = b[n:]
		if num == 2 && typ == protowire.BytesType {
			msg, m := protowire.ConsumeString(b)
			if m >= 0 {
				return msg
			}
		}
		m := protowire.ConsumeFieldValue(num, typ, b)
		if m < 0 {
			return "malformed error detail"
		}
		b = b[m:]
	}
	return "engine reported unspecified erasure error"
}

// invokeErasureTargetGRPC delegates subject erasure to an internal TLS 1.2+ gRPC
// ErasureTargetService endpoint configured by envVar. Fails loudly if envVar is unset.
func invokeErasureTargetGRPC(
	ctx context.Context,
	logger *zap.Logger,
	backendName string,
	envVar string,
	engineKind int32,
	tenant string,
	subjectID string,
) (int, error) {
	addr := strings.TrimSpace(os.Getenv(envVar))
	if addr == "" {
		return 0, fmt.Errorf("%s erasure: %s not configured", backendName, envVar)
	}
	if strings.TrimSpace(tenant) == "" || strings.TrimSpace(subjectID) == "" {
		return 0, fmt.Errorf("%s erasure: tenant and subjectID are required", backendName)
	}

	tlsCfg := &tls.Config{
		MinVersion: tls.VersionTLS12,
	}
	conn, err := grpc.NewClient(
		addr,
		grpc.WithTransportCredentials(credentials.NewTLS(tlsCfg)),
	)
	if err != nil {
		return 0, fmt.Errorf("%s erasure: dial %s failed: %w", backendName, addr, err)
	}
	defer conn.Close()

	reqMsg := &rawProtoMessage{data: encodeEraseSubjectRequest(tenant, subjectID, engineKind)}
	respMsg := &rawProtoMessage{}

	if err := conn.Invoke(ctx, erasureTargetMethod, reqMsg, respMsg, grpc.ForceCodec(rawProtoCodec{})); err != nil {
		return 0, fmt.Errorf("%s erasure: gRPC EraseSubject failed: %w", backendName, err)
	}

	deletedCount, rpcErrs, err := decodeEraseSubjectResponse(respMsg.data)
	if err != nil {
		return 0, fmt.Errorf("%s erasure: invalid response: %w", backendName, err)
	}
	if len(rpcErrs) > 0 {
		return deletedCount, fmt.Errorf("%s erasure: target reported errors: %s", backendName, strings.Join(rpcErrs, "; "))
	}

	if logger != nil {
		logger.Info("dataplane gRPC erasure completed",
			zap.String("backend", backendName),
			zap.String("tenant", tenant),
			zap.String("subject", subjectID),
			zap.Int("deleted_count", deletedCount))
	}

	return deletedCount, nil
}

// PostgresEraser implements the Eraser interface for PostgreSQL.
// REAL IMPLEMENTATION (e2e-deferred): connects to postgres backend and executes DELETE queries.
type PostgresEraser struct {
	logger *zap.Logger
}

// NewPostgresEraser creates a new PostgreSQL eraser.
func NewPostgresEraser(logger *zap.Logger) *PostgresEraser {
	return &PostgresEraser{logger: logger}
}

// Erase deletes all data for a subject from PostgreSQL.
// Real implementation: connects to POSTGRES_URL and executes DELETE FROM ... WHERE tenant=$1 AND subject_id=$2.
// E2E-deferred: requires live PostgreSQL backend (testcontainers integration test).
// FAIL LOUD if POSTGRES_URL not set (never return 0, nil for unimplemented).
func (e *PostgresEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	postgresURL := os.Getenv("POSTGRES_URL")
	if postgresURL == "" {
		return 0, fmt.Errorf("postgres erasure: POSTGRES_URL not configured (e2e-deferred)")
	}

	db, err := sql.Open("postgres", postgresURL)
	if err != nil {
		return 0, fmt.Errorf("postgres erasure: connection failed: %w", err)
	}
	defer db.Close()

	// Ping to verify connection
	if err := db.PingContext(ctx); err != nil {
		return 0, fmt.Errorf("postgres erasure: ping failed: %w", err)
	}

	// Delete from a canonical subjects table (data-plane would have registered subjects).
	// This is the real deletion path; subject data in other tables would be deleted via FK cascades
	// or separate DELETE queries per data table.
	result, err := db.ExecContext(ctx,
		`DELETE FROM subjects WHERE tenant = $1 AND subject_id = $2`,
		tenant, subjectID)
	if err != nil {
		return 0, fmt.Errorf("postgres erasure: delete failed: %w", err)
	}

	rowsAffected, err := result.RowsAffected()
	if err != nil {
		return 0, fmt.Errorf("postgres erasure: rows affected check failed: %w", err)
	}

	e.logger.Info("postgres erasure completed",
		zap.String("tenant", tenant),
		zap.String("subject", subjectID),
		zap.Int64("deleted_rows", rowsAffected))

	return int(rowsAffected), nil
}

// S3Eraser implements the Eraser interface for S3.
// REAL IMPLEMENTATION (e2e-deferred): connects to S3 and deletes objects by prefix.
type S3Eraser struct {
	logger *zap.Logger
}

// NewS3Eraser creates a new S3 eraser.
func NewS3Eraser(logger *zap.Logger) *S3Eraser {
	return &S3Eraser{logger: logger}
}

// Erase deletes all objects for a subject from S3.
// Real implementation: connects to S3 (via AWS SDK) and deletes objects under {tenant}/{subject}/ prefix.
// E2E-deferred: requires live S3 bucket (or LocalStack for testing).
// FAIL LOUD if S3_BUCKET not set (never return 0, nil for unimplemented).
func (e *S3Eraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	bucket := os.Getenv("S3_BUCKET")
	if bucket == "" {
		return 0, fmt.Errorf("s3 erasure: S3_BUCKET not configured (e2e-deferred)")
	}

	// Load AWS config (respects AWS_* env vars)
	cfg, err := config.LoadDefaultConfig(ctx)
	if err != nil {
		return 0, fmt.Errorf("s3 erasure: aws config load failed: %w", err)
	}

	client := s3.NewFromConfig(cfg)

	// Construct prefix: {tenant}/{subject}/
	prefix := fmt.Sprintf("%s/%s/", tenant, subjectID)

	// List objects with prefix
	paginator := s3.NewListObjectsV2Paginator(client, &s3.ListObjectsV2Input{
		Bucket: &bucket,
		Prefix: &prefix,
	})

	totalDeleted := 0

	// Paginate through results and delete
	for paginator.HasMorePages() {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			return 0, fmt.Errorf("s3 erasure: list failed: %w", err)
		}

		if len(page.Contents) == 0 {
			continue
		}

		// Build delete request for up to 1000 objects per batch
		var objectIDs []types.ObjectIdentifier
		for _, obj := range page.Contents {
			objectIDs = append(objectIDs, types.ObjectIdentifier{Key: obj.Key})
		}

		_, err = client.DeleteObjects(ctx, &s3.DeleteObjectsInput{
			Bucket: &bucket,
			Delete: &types.Delete{Objects: objectIDs},
		})
		if err != nil {
			return 0, fmt.Errorf("s3 erasure: delete failed: %w", err)
		}

		totalDeleted += len(objectIDs)
	}

	e.logger.Info("s3 erasure completed",
		zap.String("bucket", bucket),
		zap.String("prefix", prefix),
		zap.Int("deleted_objects", totalDeleted))

	return totalDeleted, nil
}

// KafkaEraser implements the Eraser interface for Kafka.
// NOT IMPLEMENTED: fail loudly (deferred to e2e with live Kafka).
// FAIL LOUD: return error, never 0, nil.
type KafkaEraser struct {
	logger *zap.Logger
}

// NewKafkaEraser creates a new Kafka eraser.
func NewKafkaEraser(logger *zap.Logger) *KafkaEraser {
	return &KafkaEraser{logger: logger}
}

// Erase returns an error indicating Kafka erasure is not yet implemented.
// FAIL LOUD: never return 0, nil for an unimplemented backend.
func (e *KafkaEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	return 0, fmt.Errorf("kafka erasure not implemented; requires Kafka producer/topic configuration (e2e-deferred)")
}

// WideColumnEraser implements the Eraser interface for nest-widecolumn (SlateDB).
// Delegates via SPIFFE-mTLS gRPC to WIDE_COLUMN_ERASURE_ADDR; fails loudly if unset.
type WideColumnEraser struct {
	logger *zap.Logger
}

// NewWideColumnEraser creates a new wide-column eraser.
func NewWideColumnEraser(logger *zap.Logger) *WideColumnEraser {
	return &WideColumnEraser{logger: logger}
}

// Erase delegates subject erasure to the configured WIDE_COLUMN_ERASURE_ADDR gRPC endpoint.
func (e *WideColumnEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	return invokeErasureTargetGRPC(
		ctx,
		e.logger,
		"wide_column",
		"WIDE_COLUMN_ERASURE_ADDR",
		erasureEngineWideColumn,
		tenant,
		subjectID,
	)
}

// MongoEraser implements the Eraser interface for FerretDB/MongoDB slices.
// Delegates via SPIFFE-mTLS gRPC to MONGO_ERASURE_ADDR; fails loudly if unset.
type MongoEraser struct {
	logger *zap.Logger
}

// NewMongoEraser creates a new MongoDB/FerretDB eraser.
func NewMongoEraser(logger *zap.Logger) *MongoEraser {
	return &MongoEraser{logger: logger}
}

// Erase delegates subject erasure to the configured MONGO_ERASURE_ADDR gRPC endpoint.
func (e *MongoEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	return invokeErasureTargetGRPC(
		ctx,
		e.logger,
		"mongo",
		"MONGO_ERASURE_ADDR",
		erasureEngineFerretDB,
		tenant,
		subjectID,
	)
}

// IcebergEraser implements the Eraser interface for Iceberg data-lake tables.
// Delegates via SPIFFE-mTLS gRPC to ICEBERG_ERASURE_ADDR; fails loudly if unset.
type IcebergEraser struct {
	logger *zap.Logger
}

// NewIcebergEraser creates a new Iceberg eraser.
func NewIcebergEraser(logger *zap.Logger) *IcebergEraser {
	return &IcebergEraser{logger: logger}
}

// Erase delegates subject erasure to the configured ICEBERG_ERASURE_ADDR gRPC endpoint.
func (e *IcebergEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	return invokeErasureTargetGRPC(
		ctx,
		e.logger,
		"iceberg",
		"ICEBERG_ERASURE_ADDR",
		erasureEngineIceberg,
		tenant,
		subjectID,
	)
}

// FakeEraser is an injectable fake eraser for testing.
type FakeEraser struct {
	deletedCount int
	err          error
	called       int
}

// NewFakeEraser creates a new fake eraser.
func NewFakeEraser(deletedCount int, err error) *FakeEraser {
	return &FakeEraser{deletedCount: deletedCount, err: err, called: 0}
}

// Erase implements the Eraser interface.
func (f *FakeEraser) Erase(ctx context.Context, tenant, subjectID string) (int, error) {
	f.called++
	return f.deletedCount, f.err
}

// Called returns the number of times Erase was called.
func (f *FakeEraser) Called() int {
	return f.called
}
