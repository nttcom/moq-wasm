//! Input that must end an unauthenticated connection.

use rml_rtmp::{
    chunk_io::ChunkSerializer,
    messages::{MessagePayload, RtmpMessage},
    rml_amf0::Amf0Value,
    time::RtmpTimestamp,
};

use super::*;

/// The chunks of one command message, at the initial chunk size of 128 bytes.
fn command_chunks(data: Vec<u8>) -> Vec<u8> {
    let payload = MessagePayload {
        timestamp: RtmpTimestamp::new(0),
        type_id: 20,
        message_stream_id: 0,
        data: data.into(),
    };
    ChunkSerializer::new()
        .serialize(&payload, false, false)
        .unwrap()
        .bytes
}

/// Runs `handle_connection` while the client sends `bytes` after the handshake.
async fn result_of_sending(bytes: Vec<u8>) -> Result<()> {
    let (mut client, server) = connected_pair().await;
    let _client = tokio::spawn(async move {
        complete_client_handshake(&mut client).await;
        let (mut reader, mut writer) = tokio::io::split(client);
        tokio::join!(
            async {
                // The server closes the connection before taking everything.
                let _ = writer.write_all(&bytes).await;
            },
            read_until_closed(&mut reader),
        );
    });
    timeout(
        TEST_TIMEOUT,
        handle_connection(server, "test", &options(), false, publish_by()),
    )
    .await
    .expect("the connection is still open")
}

#[tokio::test]
async fn a_deeply_nested_command_from_an_unauthenticated_client_ends_the_connection() {
    // Arrange: the deepest strict array an RTMP message can hold, 5 bytes a level
    let nested = [0x0a, 0, 0, 0, 1].repeat(0xFF_FFFF / 5);

    // Act
    let result = result_of_sending(command_chunks(nested)).await;

    // Assert
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("RTMP message"), "{error}");
}

#[tokio::test]
async fn a_deeply_nested_command_within_the_length_limit_ends_the_connection() {
    // Arrange: 64 KiB of nested strict arrays, 13,107 levels
    let nested = [0x0a, 0, 0, 0, 1].repeat(64 * 1024 / 5);

    // Act
    let result = result_of_sending(command_chunks(nested)).await;

    // Assert
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("AMF0 container markers"), "{error}");
}

#[tokio::test]
async fn a_client_that_keeps_creating_streams_is_closed() {
    // Arrange: no `connect` first, which `createStream` does not need
    let command = RtmpMessage::Amf0Command {
        command_name: "createStream".to_string(),
        transaction_id: 2.0,
        command_object: Amf0Value::Null,
        additional_arguments: Vec::new(),
    };
    let data = command
        .into_message_payload(RtmpTimestamp::new(0), 0)
        .unwrap()
        .data;

    // Act: the client keeps the connection open after them
    let result = result_of_sending(command_chunks(data.to_vec()).repeat(1025)).await;

    // Assert
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("createStream"), "{error}");
}

#[tokio::test]
async fn a_message_started_inside_an_incomplete_one_ends_the_connection() {
    // Arrange: 128 of 1,000 bytes, then a whole 100-byte message on the same
    // chunk stream, which the deserializer appends to the first one forever
    let header = |length: u32| {
        let mut header = vec![0x03, 0, 0, 0];
        header.extend_from_slice(&length.to_be_bytes()[1..]);
        header.extend_from_slice(&[20, 0, 0, 0, 0]);
        header
    };
    let bytes = [header(1000), vec![0x05; 128], header(100), vec![0x05; 100]].concat();

    // Act: the client keeps the connection open and sends nothing more
    let result = result_of_sending(bytes).await;

    // Assert
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("incomplete"), "{error}");
}
