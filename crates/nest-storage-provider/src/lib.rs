//! Nest storage provider abstraction.
//!
//! Defines the provider-neutral interface svc-storage uses to provision and
//! manage external cloud storage backends (AWS, GCP, Azure, DigitalOcean,
//! Vultr, Linode), one cargo feature per provider.
#![forbid(unsafe_code)]
