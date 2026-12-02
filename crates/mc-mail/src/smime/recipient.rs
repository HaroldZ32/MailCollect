use cms::{
    authenveloped_data::AuthEnvelopedData,
    cert::IssuerAndSerialNumber,
    content_info::ContentInfo,
    enveloped_data::{
        EnvelopedData, KeyAgreeRecipientIdentifier, RecipientIdentifier, RecipientInfo,
    },
};
use der::{Decode, asn1::ObjectIdentifier};
use x509_cert::{Certificate, ext::pkix::SubjectKeyIdentifier};

use crate::security::{CryptoError as E, Result};

const ENVELOPED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.3");
const AUTH_ENVELOPED_DATA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.1.23");

pub(super) fn matches(cipher: &[u8], certificates: &[Vec<u8>]) -> Result<bool> {
    if certificates.is_empty() {
        return Ok(false);
    }
    let cms = ContentInfo::from_der(cipher).map_err(|_| E::Invalid)?;
    let recipients = match cms.content_type {
        ENVELOPED_DATA => {
            cms.content
                .decode_as::<EnvelopedData>()
                .map_err(|_| E::Invalid)?
                .recip_infos
        }
        AUTH_ENVELOPED_DATA => {
            cms.content
                .decode_as::<AuthEnvelopedData>()
                .map_err(|_| E::Invalid)?
                .recip_infos
        }
        _ => return Err(E::Invalid),
    };
    for cert in certificates {
        let cert = Certificate::from_der(cert).map_err(|_| E::Invalid)?;
        let identity = cert.tbs_certificate();
        let ski = identity
            .get_extension::<SubjectKeyIdentifier>()
            .map_err(|_| E::Invalid)?
            .map(|(_, key)| key);
        let issuer_matches = |candidate: &IssuerAndSerialNumber| {
            candidate.issuer == *identity.issuer()
                && candidate.serial_number == *identity.serial_number()
        };
        let ski_matches = |candidate: &SubjectKeyIdentifier| ski.as_ref() == Some(candidate);
        let matched = recipients.0.iter().any(|recipient| match recipient {
            RecipientInfo::Ktri(entry) => match &entry.rid {
                RecipientIdentifier::IssuerAndSerialNumber(value) => issuer_matches(value),
                RecipientIdentifier::SubjectKeyIdentifier(value) => ski_matches(value),
            },
            RecipientInfo::Kari(entry) => {
                entry
                    .recipient_enc_keys
                    .iter()
                    .any(|recipient| match &recipient.rid {
                        KeyAgreeRecipientIdentifier::IssuerAndSerialNumber(value) => {
                            issuer_matches(value)
                        }
                        KeyAgreeRecipientIdentifier::RKeyId(value) => {
                            ski_matches(&value.subject_key_identifier)
                        }
                    })
            }
            RecipientInfo::Kekri(_) | RecipientInfo::Pwri(_) | RecipientInfo::Ori(_) => false,
        });
        if matched {
            return Ok(true);
        }
    }
    Ok(false)
}
