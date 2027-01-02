//! Wire protocol adapters for the unified `nest-db-proxy` front door:
//! MongoDB `:27017` `OP_MSG` (`0x07dd`) and Arrow Flight SQL `:32010`.

pub mod flight_sql;
pub mod mongo_opmsg;

pub use flight_sql::{
    FlightAction, FlightDataFrame, FlightDescriptor, FlightInfo, FlightSqlAdapter,
    FlightSqlExecutor, FlightTicket, FLIGHT_SQL_PORT,
};
pub use mongo_opmsg::{
    enforce_tenant_db_prefix, MongoAuthMechanism, MongoAuthRequest, MongoMsgHeader,
    MongoOpMsgFrame, MongoOpMsgRouter, MONGO_OP_MSG_CODE, MONGO_WIRE_PORT,
};
