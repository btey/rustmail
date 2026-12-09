//! The WBXML code pages of Exchange ActiveSync (MS-ASWBXML): for each page its
//! number, its namespace name and the tag tokens it defines.
//!
//! The tables were written from the public protocol document by hand. A tag
//! the document leaves out or that was withdrawn from the protocol is simply
//! not listed; the decoder keeps unknown tokens as numbers, so such a tag in
//! a server's answer is skipped by name lookups and never makes a parse fail.
//! Pages the client does not use (3 AirNotify, 19 DocumentLibrary, 23 Notes,
//! 24 RightsManagement) are left out. Tokens we are less sure of carry a
//! comment and were checked only against memory of the document, not against
//! a server.

macro_rules! page {
    ($($token:literal $name:literal),* $(,)?) => {
        &[$(($token, $name)),*]
    };
}

/// `(page number, namespace, [(token, tag name)])`.
pub(crate) type Page = (u8, &'static str, &'static [(u8, &'static str)]);

pub(crate) static PAGES: &[Page] = &[
    (
        0,
        "AirSync",
        page![
            0x05 "Sync", 0x06 "Responses", 0x07 "Add", 0x08 "Change", 0x09 "Delete",
            0x0A "Fetch", 0x0B "SyncKey", 0x0C "ClientId", 0x0D "ServerId", 0x0E "Status",
            0x0F "Collection", 0x10 "Class", 0x12 "CollectionId", 0x13 "GetChanges",
            0x14 "MoreAvailable", 0x15 "WindowSize", 0x16 "Commands", 0x17 "Options",
            0x18 "FilterType", 0x1B "Conflict", 0x1C "Collections", 0x1D "ApplicationData",
            0x1E "DeletesAsMoves", 0x20 "Supported", 0x21 "SoftDelete", 0x22 "MIMESupport",
            0x23 "MIMETruncation", 0x24 "Wait", 0x25 "Limit", 0x26 "Partial",
            0x27 "ConversationMode", 0x28 "MaxItems", 0x29 "HeartbeatInterval",
        ],
    ),
    (
        1,
        "Contacts",
        page![
            0x05 "Anniversary", 0x06 "AssistantName", 0x07 "AssistantPhoneNumber",
            0x08 "Birthday", 0x0C "Business2PhoneNumber", 0x0D "BusinessAddressCity",
            0x0E "BusinessAddressCountry", 0x0F "BusinessAddressPostalCode",
            0x10 "BusinessAddressState", 0x11 "BusinessAddressStreet",
            0x12 "BusinessFaxNumber", 0x13 "BusinessPhoneNumber", 0x14 "CarPhoneNumber",
            0x15 "Categories", 0x16 "Category", 0x17 "Children", 0x18 "Child",
            0x19 "CompanyName", 0x1A "Department", 0x1B "Email1Address",
            0x1C "Email2Address", 0x1D "Email3Address", 0x1E "FileAs", 0x1F "FirstName",
            0x20 "Home2PhoneNumber", 0x21 "HomeAddressCity", 0x22 "HomeAddressCountry",
            0x23 "HomeAddressPostalCode", 0x24 "HomeAddressState", 0x25 "HomeAddressStreet",
            0x26 "HomeFaxNumber", 0x27 "HomePhoneNumber", 0x28 "JobTitle", 0x29 "LastName",
            0x2A "MiddleName", 0x2B "MobilePhoneNumber", 0x2C "OfficeLocation",
            0x2D "OtherAddressCity", 0x2E "OtherAddressCountry",
            0x2F "OtherAddressPostalCode", 0x30 "OtherAddressState",
            0x31 "OtherAddressStreet", 0x32 "PagerNumber", 0x33 "RadioPhoneNumber",
            0x34 "Spouse", 0x35 "Suffix", 0x36 "Title", 0x37 "WebPage",
            0x38 "YomiCompanyName", 0x39 "YomiFirstName", 0x3A "YomiLastName",
            0x3C "Picture", 0x3D "Alias", 0x3E "WeightedRank",
        ],
    ),
    (
        2,
        "Email",
        page![
            0x06 "Attachments", 0x07 "AttName", 0x08 "AttSize", 0x09 "Att0Id",
            0x0A "AttMethod", 0x0B "AttRemoved", 0x0C "Body", 0x0D "BodySize",
            0x0E "BodyTruncated", 0x0F "DateReceived", 0x10 "DisplayName",
            0x11 "DisplayTo", 0x12 "Importance", 0x13 "MessageClass", 0x14 "Subject",
            0x15 "Read", 0x16 "To", 0x17 "Cc", 0x18 "From", 0x19 "ReplyTo",
            0x1A "AllDayEvent", 0x1B "Categories", 0x1C "Category", 0x1D "DtStamp",
            0x1E "EndTime", 0x1F "InstanceType", 0x20 "BusyStatus", 0x21 "Location",
            0x22 "MeetingRequest", 0x23 "Organizer", 0x24 "RecurrenceId", 0x25 "Reminder",
            0x26 "ResponseRequested", 0x27 "Recurrences", 0x28 "Recurrence", 0x29 "Type",
            0x2A "Until", 0x2B "Occurrences", 0x2C "Interval", 0x2D "DayOfWeek",
            0x2E "DayOfMonth", 0x2F "WeekOfMonth", 0x30 "MonthOfYear", 0x31 "StartTime",
            0x32 "Sensitivity", 0x33 "TimeZone", 0x34 "GlobalObjId", 0x35 "ThreadTopic",
            0x36 "MIMEData", 0x37 "MIMETruncated", 0x38 "MIMESize", 0x39 "InternetCPID",
            0x3A "Flag", 0x3B "FlagStatus", 0x3C "ContentClass", 0x3D "FlagType",
            0x3E "CompleteTime", 0x3F "DisallowNewTimeProposal",
        ],
    ),
    (
        4,
        "Calendar",
        page![
            0x05 "TimeZone", 0x06 "AllDayEvent", 0x07 "Attendees", 0x08 "Attendee",
            0x09 "AttendeeEmail", 0x0A "AttendeeName", 0x0C "BodyTruncated",
            0x0D "BusyStatus", 0x0E "Categories", 0x0F "Category", 0x11 "DtStamp",
            0x12 "EndTime", 0x13 "Exception", 0x14 "Exceptions", 0x15 "Deleted",
            0x16 "ExceptionStartTime", 0x17 "Location", 0x18 "MeetingStatus",
            0x19 "OrganizerEmail", 0x1A "OrganizerName", 0x1B "Recurrence", 0x1C "Type",
            0x1D "Until", 0x1E "Occurrences", 0x1F "Interval", 0x20 "DayOfWeek",
            0x21 "DayOfMonth", 0x22 "WeekOfMonth", 0x23 "MonthOfYear", 0x24 "Reminder",
            0x25 "Sensitivity", 0x26 "Subject", 0x27 "StartTime", 0x28 "UID",
            0x29 "AttendeeStatus", 0x2A "AttendeeType",
            // Checked against MS-ASWBXML code page 4 on 2026-12-05. Tokens
            // 0x2B-0x32 are unassigned there; the names for 0x05, 0x09 and
            // 0x0A (Timezone, Email, Name in the document) are kept as the
            // internal names the mapping code already uses.
            0x0B "Body", 0x33 "DisallowNewTimeProposal", 0x34 "ResponseRequested",
            0x35 "AppointmentReplyTime", 0x36 "ResponseType", 0x37 "CalendarType",
            0x38 "IsLeapMonth", 0x39 "FirstDayOfWeek", 0x3A "OnlineMeetingConfLink",
            0x3B "OnlineMeetingExternalLink", 0x3C "ClientUid",
        ],
    ),
    (
        5,
        "Move",
        page![
            0x05 "MoveItems", 0x06 "Move", 0x07 "SrcMsgId", 0x08 "SrcFldId",
            0x09 "DstFldId", 0x0A "Response", 0x0B "Status", 0x0C "DstMsgId",
        ],
    ),
    (
        6,
        "ItemEstimate",
        page![
            0x05 "GetItemEstimate", 0x06 "Version", 0x07 "Collections", 0x08 "Collection",
            0x09 "Class", 0x0A "CollectionId", 0x0B "DateTime", 0x0C "Estimate",
            0x0D "Response", 0x0E "Status",
        ],
    ),
    (
        7,
        "FolderHierarchy",
        page![
            0x07 "DisplayName", 0x08 "ServerId", 0x09 "ParentId", 0x0A "Type",
            0x0C "Status", 0x0E "Changes", 0x0F "Add", 0x10 "Delete", 0x11 "Update",
            0x12 "SyncKey", 0x13 "FolderCreate", 0x14 "FolderDelete", 0x15 "FolderUpdate",
            0x16 "FolderSync", 0x17 "Count",
        ],
    ),
    (
        8,
        "MeetingResponse",
        page![
            0x05 "CalendarId", 0x06 "CollectionId", 0x07 "MeetingResponse",
            0x08 "RequestId", 0x09 "Request", 0x0A "Result", 0x0B "Status",
            0x0C "UserResponse",
        ],
    ),
    (
        9,
        "Tasks",
        page![
            0x06 "BodySize", 0x07 "BodyTruncated", 0x08 "Categories", 0x09 "Category",
            0x0A "Complete", 0x0B "DateCompleted", 0x0C "DueDate", 0x0D "UtcDueDate",
            0x0E "Importance", 0x0F "Recurrence", 0x10 "Type", 0x11 "Start", 0x12 "Until",
            0x13 "Occurrences", 0x14 "Interval", 0x15 "DayOfMonth", 0x16 "DayOfWeek",
            0x17 "WeekOfMonth", 0x18 "MonthOfYear", 0x19 "Regenerate", 0x1A "DeadOccur",
            0x1B "ReminderSet", 0x1C "ReminderTime", 0x1D "Sensitivity", 0x1E "StartDate",
            0x1F "UtcStartDate", 0x20 "Subject", 0x22 "OrdinalDate", 0x23 "SubOrdinalDate",
            0x24 "CalendarType", 0x25 "IsLeapMonth", 0x26 "FirstDayOfWeek",
        ],
    ),
    (
        10,
        "ResolveRecipients",
        page![
            0x05 "ResolveRecipients", 0x06 "Response", 0x07 "Status", 0x08 "Type",
            0x09 "Recipient", 0x0A "DisplayName", 0x0B "EmailAddress", 0x0C "Certificates",
            0x0D "Certificate", 0x0E "MiniCertificate", 0x0F "Options", 0x10 "To",
            0x11 "CertificateRetrieval", 0x12 "RecipientCount", 0x13 "MaxCertificates",
            0x14 "MaxAmbiguousRecipients", 0x15 "CertificateCount", 0x16 "Availability",
            0x17 "StartTime", 0x18 "EndTime", 0x19 "MergedFreeBusy", 0x1A "Picture",
            0x1B "MaxSize", 0x1C "Data", 0x1D "MaxPictures",
        ],
    ),
    (
        11,
        "ValidateCert",
        page![
            0x05 "ValidateCert", 0x06 "Certificates", 0x07 "Certificate",
            0x08 "CertificateChain", 0x09 "CheckCRL", 0x0A "Status",
        ],
    ),
    (
        12,
        "Contacts2",
        page![
            0x05 "CustomerId", 0x06 "GovernmentId", 0x07 "IMAddress", 0x08 "IMAddress2",
            0x09 "IMAddress3", 0x0A "ManagerName", 0x0B "CompanyMainPhone",
            0x0C "AccountName", 0x0D "NickName", 0x0E "MMS",
        ],
    ),
    (
        13,
        "Ping",
        page![
            0x05 "Ping", 0x07 "Status", 0x08 "HeartbeatInterval", 0x09 "Folders",
            0x0A "Folder", 0x0B "Id", 0x0C "Class", 0x0D "MaxFolders",
        ],
    ),
    (
        14,
        "Provision",
        page![
            0x05 "Provision", 0x06 "Policies", 0x07 "Policy", 0x08 "PolicyType",
            0x09 "PolicyKey", 0x0A "Data", 0x0B "Status", 0x0C "RemoteWipe",
            0x0D "EASProvisionDoc", 0x0E "DevicePasswordEnabled",
            0x0F "AlphanumericDevicePasswordRequired", 0x10 "RequireStorageCardEncryption",
            0x11 "PasswordRecoveryEnabled", 0x12 "DocumentBrowseEnabled",
            0x13 "AttachmentsEnabled", 0x14 "MinDevicePasswordLength",
            0x15 "MaxInactivityTimeDeviceLock", 0x16 "MaxDevicePasswordFailedAttempts",
            0x17 "MaxAttachmentSize", 0x18 "AllowSimpleDevicePassword",
            0x19 "DevicePasswordExpiration", 0x1A "DevicePasswordHistory",
            0x1B "AllowStorageCard", 0x1C "AllowCamera", 0x1D "RequireDeviceEncryption",
            0x1E "AllowUnsignedApplications", 0x1F "AllowUnsignedInstallationPackages",
            0x20 "MinDevicePasswordComplexCharacters", 0x21 "AllowWiFi",
            0x22 "AllowTextMessaging", 0x23 "AllowPOPIMAPEmail", 0x24 "AllowBluetooth",
            0x25 "AllowIrDA", 0x26 "RequireManualSyncWhenRoaming", 0x27 "AllowDesktopSync",
            0x28 "MaxCalendarAgeFilter", 0x29 "AllowHTMLEmail", 0x2A "MaxEmailAgeFilter",
            0x2B "MaxEmailBodyTruncationSize", 0x2C "MaxEmailHTMLBodyTruncationSize",
            0x2D "RequireSignedSMIMEMessages", 0x2E "RequireEncryptedSMIMEMessages",
            0x2F "RequireSignedSMIMEAlgorithm", 0x30 "RequireEncryptionSMIMEAlgorithm",
            0x31 "AllowSMIMEEncryptionAlgorithmNegotiation", 0x32 "AllowSMIMESoftCerts",
            0x33 "AllowBrowser", 0x34 "AllowConsumerEmail", 0x35 "AllowRemoteDesktop",
            0x36 "AllowInternetSharing", 0x37 "UnapprovedInROMApplicationList",
            0x38 "ApplicationName", 0x39 "ApprovedApplicationList", 0x3A "Hash",
        ],
    ),
    (
        15,
        "Search",
        page![
            0x05 "Search", 0x07 "Store", 0x08 "Name", 0x09 "Query", 0x0A "Options",
            0x0B "Range", 0x0C "Status", 0x0D "Response", 0x0E "Result",
            0x0F "Properties", 0x10 "Total", 0x11 "EqualTo", 0x12 "Value", 0x13 "And",
            0x14 "Or", 0x15 "FreeText", 0x17 "DeepTraversal", 0x18 "LongId",
            0x19 "RebuildResults", 0x1A "UserName", 0x1B "Password", 0x1C "ConversationId",
            0x1D "Picture", 0x1E "MaxSize", 0x1F "MaxPictures",
        ],
    ),
    (
        16,
        "GAL",
        page![
            0x05 "DisplayName", 0x06 "Phone", 0x07 "Office", 0x08 "Title", 0x09 "Company",
            0x0A "Alias", 0x0B "FirstName", 0x0C "LastName", 0x0D "HomePhone",
            0x0E "MobilePhone", 0x0F "EmailAddress", 0x10 "Picture", 0x11 "Status",
            0x12 "Data",
        ],
    ),
    (
        17,
        "AirSyncBase",
        page![
            0x05 "BodyPreference", 0x06 "Type", 0x07 "TruncationSize", 0x08 "AllOrNone",
            0x0A "Body", 0x0B "Data", 0x0C "EstimatedDataSize", 0x0D "Truncated",
            0x0E "Attachments", 0x0F "Attachment", 0x10 "DisplayName", 0x11 "FileReference",
            0x12 "Method", 0x13 "ContentId", 0x14 "ContentLocation", 0x15 "IsInline",
            0x16 "NativeBodyType", 0x17 "ContentType", 0x18 "Preview",
            0x19 "BodyPartPreference", 0x1A "BodyPart", 0x1B "Status",
        ],
    ),
    (
        18,
        "Settings",
        page![
            0x05 "Settings", 0x06 "Status", 0x07 "Get", 0x08 "Set", 0x09 "Oof",
            0x0A "OofState", 0x0B "StartTime", 0x0C "EndTime", 0x0D "OofMessage",
            0x0E "AppliesToInternal", 0x0F "AppliesToExternalKnown",
            0x10 "AppliesToExternalUnknown", 0x11 "Enabled", 0x12 "ReplyMessage",
            0x13 "BodyType", 0x14 "DevicePassword", 0x15 "Password",
            0x16 "DeviceInformation", 0x17 "Model", 0x18 "IMEI", 0x19 "FriendlyName",
            0x1A "OS", 0x1B "OSLanguage", 0x1C "PhoneNumber", 0x1D "UserInformation",
            0x1E "EmailAddresses", 0x1F "SmtpAddress", 0x20 "UserAgent",
            0x21 "EnableOutboundSMS", 0x22 "MobileOperator", 0x23 "PrimarySmtpAddress",
            0x24 "Accounts", 0x25 "Account", 0x26 "AccountId", 0x27 "AccountName",
            0x28 "UserDisplayName", 0x29 "SendDisabled", 0x2B "RightsManagementInformation",
        ],
    ),
    (
        20,
        "ItemOperations",
        page![
            0x05 "ItemOperations", 0x06 "Fetch", 0x07 "Store", 0x08 "Options",
            0x09 "Range", 0x0A "Total", 0x0B "Properties", 0x0C "Data", 0x0D "Status",
            0x0E "Response", 0x0F "Version", 0x10 "Schema", 0x11 "Part",
            0x12 "EmptyFolderContents", 0x13 "DeleteSubFolders", 0x14 "UserName",
            0x15 "Password", 0x16 "Move", 0x17 "DstFldId", 0x18 "ConversationId",
            0x19 "MoveAlways",
        ],
    ),
    (
        21,
        "ComposeMail",
        page![
            0x05 "SendMail", 0x06 "SmartForward", 0x07 "SmartReply", 0x08 "SaveInSentItems",
            0x09 "ReplaceMime", 0x0B "Source", 0x0C "FolderId", 0x0D "ItemId",
            0x0E "LongId", 0x0F "InstanceId", 0x10 "Mime", 0x11 "ClientId",
            0x12 "Status", 0x13 "AccountId",
        ],
    ),
    (
        22,
        "Email2",
        page![
            0x05 "UmCallerID", 0x06 "UmUserNotes", 0x07 "UmAttDuration", 0x08 "UmAttOrder",
            0x09 "ConversationId", 0x0A "ConversationIndex", 0x0B "LastVerbExecuted",
            0x0C "LastVerbExecutionTime", 0x0D "ReceivedAsBcc", 0x0E "Sender",
            0x0F "CalendarType", 0x10 "IsLeapMonth", 0x11 "AccountId",
            0x12 "FirstDayOfWeek", 0x13 "MeetingMessageType",
        ],
    ),
];

/// The namespace and tag name of a token, when the tables know it.
pub fn tag_name(page: u8, token: u8) -> Option<(&'static str, &'static str)> {
    let (_, namespace, tags) = PAGES.iter().find(|(number, _, _)| *number == page)?;
    let (_, name) = tags.iter().find(|(known, _)| *known == token)?;
    Some((namespace, name))
}

/// The page number and token of `namespace:name`.
pub fn tag_token(namespace: &str, name: &str) -> Option<(u8, u8)> {
    let (number, _, tags) = PAGES.iter().find(|(_, known, _)| *known == namespace)?;
    let (token, _) = tags.iter().find(|(_, known)| *known == name)?;
    Some((*number, *token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_name_and_token_is_unique_within_its_page_and_resolves_both_ways() {
        let mut pages = HashSet::new();
        let mut namespaces = HashSet::new();
        for (number, namespace, tags) in PAGES {
            assert!(pages.insert(*number), "page {number} twice");
            assert!(namespaces.insert(*namespace), "namespace {namespace} twice");
            let mut tokens = HashSet::new();
            let mut names = HashSet::new();
            for (token, name) in *tags {
                assert!((0x05..=0x3F).contains(token), "{namespace}:{name} token");
                assert!(tokens.insert(*token), "{namespace} token {token:#x} twice");
                assert!(names.insert(*name), "{namespace}:{name} twice");
                assert_eq!(tag_name(*number, *token), Some((*namespace, *name)));
                assert_eq!(tag_token(namespace, name), Some((*number, *token)));
            }
        }
    }

    #[test]
    fn the_tokens_the_protocol_documents_use_in_their_examples_match() {
        // MS-ASWBXML and MS-ASCMD examples: <FolderSync><SyncKey>, <Sync>,
        // <Provision><Policies><Policy><PolicyType>.
        assert_eq!(tag_token("FolderHierarchy", "FolderSync"), Some((7, 0x16)));
        assert_eq!(tag_token("FolderHierarchy", "SyncKey"), Some((7, 0x12)));
        assert_eq!(tag_token("AirSync", "Sync"), Some((0, 0x05)));
        assert_eq!(tag_token("AirSync", "Collections"), Some((0, 0x1C)));
        assert_eq!(tag_token("Provision", "Provision"), Some((14, 0x05)));
        assert_eq!(tag_token("Provision", "PolicyType"), Some((14, 0x08)));
        assert_eq!(tag_token("Provision", "PolicyKey"), Some((14, 0x09)));
        assert_eq!(tag_token("ComposeMail", "SendMail"), Some((21, 0x05)));
        assert_eq!(tag_token("Ping", "Ping"), Some((13, 0x05)));
        // Checked against MS-ASWBXML code page 4 (2026-12-05); the tokens after
        // AttendeeType (0x2A) skip 0x2B-0x32.
        assert_eq!(tag_token("Calendar", "AttendeeType"), Some((4, 0x2A)));
        assert_eq!(tag_token("Calendar", "ResponseRequested"), Some((4, 0x34)));
        assert_eq!(tag_token("Calendar", "ResponseType"), Some((4, 0x36)));
        assert_eq!(
            tag_token("Calendar", "OnlineMeetingConfLink"),
            Some((4, 0x3A))
        );
        assert_eq!(tag_token("Calendar", "ClientUid"), Some((4, 0x3C)));
        assert_eq!(tag_token("Nope", "Sync"), None);
        assert_eq!(tag_token("AirSync", "Nope"), None);
    }
}
