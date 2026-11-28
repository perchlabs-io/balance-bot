FROM rust:1.82 as build

RUN USER=gilbertnm cargo new --bin balance_bot
WORKDIR /balance_bot

COPY ./Cargo.lock ./Cargo.lock
COPY ./Cargo.toml ./Cargo.toml


RUN RUSTFLAGS="--cfg tokio_unstable" cargo build
RUN rm src/*.rs

COPY ./src ./src

RUN rm ./target/debug/deps/balance_bot*
RUN RUSTFLAGS="--cfg tokio_unstable" cargo build

FROM rust:1.82

COPY --from=build /balance_bot/target/debug/balance_bot .

CMD ["./balance_bot"]
